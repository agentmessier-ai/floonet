//! MCP over Streamable HTTP, served by `fld` for a client on the LAN.
//!
//! Off until `fl mcp-http on`, and then plain HTTP with a bearer token per
//! client: no TLS, so anyone who can read the network between the two hosts
//! reads the token and the traffic. Each token is ONE fixed identity
//! (`<machine>/http/<name>`); see `mcp::Caller`.
//!
//! Stateless on purpose. `POST /mcp` takes one JSON-RPC message (or a batch)
//! and answers with `application/json`, which the transport allows even when
//! the client also accepts `text/event-stream`. There is no server-initiated
//! stream and no session id, so `GET` is 405 and a request needs nothing from
//! an earlier one.

use crate::mcp::{self, Caller};
use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Next to the peer port (47400), which this is not.
pub const DEFAULT_PORT: u16 = 47401;
pub const DEFAULT_NAME: &str = "langalpha";

/// A request that is not a tool call is a few hundred bytes and a message is
/// prose, but a message can carry images: four at their cap, base64, is about
/// 27 MiB.
const MAX_BODY: usize = 32 * 1024 * 1024;
/// Generous for a peer search; the work is not cancelled when it passes, but
/// the client stops waiting on it.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Tool calls running at once. Each holds a blocking thread and a database
/// connection; beyond this the answer is 503, not a growing queue.
const MAX_IN_FLIGHT: usize = 8;
const TOKEN_BYTES: usize = 32;

/// The persisted setting, and the only copy of each token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
    pub port: u16,
    /// The one address to listen on; `None` is every interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<IpAddr>,
    #[serde(default)]
    pub clients: Vec<HttpClient>,
    /// The layout before `clients`, which held one client. Read so a setting
    /// written by an older version keeps its client and token, folded into
    /// `clients` on load, and never written back.
    #[serde(default, skip_serializing)]
    name: Option<String>,
    #[serde(default, skip_serializing)]
    token: Option<String>,
}

/// One client: the name its messages carry, and its token.
///
/// The token is never written to `mcp-http.json`: it lives in fld's secret
/// store (`crate::secrets`), where an agent running as the same user cannot
/// read it without the user's approval. It is still read from the file, once,
/// so a setting from an older version is migrated rather than lost.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpClient {
    pub name: String,
    #[serde(default, skip_serializing)]
    pub token: String,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Held around every read-change-write of the setting and the tokens. Two
/// files and several programs: without it an `add` and a `remove` at the same
/// moment undid each other, and a removed client kept its access.
pub fn lock_settings() -> Result<std::fs::File> {
    std::fs::create_dir_all(tp_db::teleport_dir())?;
    crate::lock_file(&tp_db::teleport_dir().join("mcp-http.lock"), None)
}

pub fn config_path() -> PathBuf {
    tp_db::teleport_dir().join("mcp-http.json")
}

impl Config {
    /// `None` when it was never turned on. An unreadable or corrupt file is an
    /// error, not "off": off must mean chosen or absent.
    pub fn load() -> Result<Option<Config>> {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(
                Config::parse(&text).with_context(|| format!("parse {}", path.display()))?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// `load` for a command that will save. Tokens an older version left in the
    /// file are moved to the secret store first, because `save` drops them.
    pub fn load_to_change() -> Result<Option<Config>> {
        let Some(cfg) = Config::load()? else {
            return Ok(None);
        };
        let legacy = cfg.legacy_tokens();
        if !legacy.is_empty() {
            crate::secrets::Store::current().update(|s| {
                for (name, token) in legacy {
                    s.tokens.entry(name).or_insert(token);
                }
                Ok(())
            })?;
        }
        Ok(Some(cfg))
    }

    /// Written to a sibling created 0600 and renamed over the target, so the
    /// token is never in a file with wider permissions, not even for an
    /// instant, and a reader never sees half of it.
    pub fn save(&self) -> Result<()> {
        let path = config_path();
        let dir = path.parent().context("config path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".mcp-http.json.{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }

    fn parse(text: &str) -> serde_json::Result<Config> {
        let mut cfg: Config = serde_json::from_str(text)?;
        if let (Some(name), Some(token)) = (cfg.name.take(), cfg.token.take()) {
            if !token.is_empty() && cfg.client(&name).is_none() {
                cfg.clients.insert(0, HttpClient { name, token });
            }
        }
        Ok(cfg)
    }

    /// A setting with no clients yet, off until `enabled` is set.
    pub fn new(port: u16) -> Config {
        Config {
            enabled: false,
            port,
            bind: None,
            clients: Vec::new(),
            name: None,
            token: None,
        }
    }

    pub fn client(&self, name: &str) -> Option<&HttpClient> {
        self.clients.iter().find(|c| c.name == name)
    }

    /// The client a token belongs to. Clients with no token (none stored yet)
    /// never match. Every client's token is compared, in
    /// equal time, so how long this takes says nothing about which one, or
    /// how much of one, matched.
    fn client_with_token(&self, given: &str) -> Option<&HttpClient> {
        let mut found = None;
        for c in &self.clients {
            if token_matches(given.as_bytes(), c.token.as_bytes())
                && !given.is_empty()
                && !c.token.is_empty()
            {
                found = Some(c);
            }
        }
        found
    }

    pub fn bind_addr(&self) -> SocketAddr {
        bind_addr(self.bind, self.port)
    }

    /// Tokens an older version wrote into the file, by client name.
    pub fn legacy_tokens(&self) -> std::collections::BTreeMap<String, String> {
        self.clients
            .iter()
            .filter(|c| !c.token.is_empty())
            .map(|c| (c.name.clone(), c.token.clone()))
            .collect()
    }

    /// Each client's token from the secret store.
    pub fn fill_tokens(&mut self, secrets: &crate::secrets::Secrets) {
        for c in &mut self.clients {
            c.token = secrets.tokens.get(&c.name).cloned().unwrap_or_default();
        }
    }
}

/// What fld does before serving: make sure the secret store exists and holds
/// a token for every configured client, and move any token still in the file
/// into it.
///
/// Run by fld only, so the Keychain item it creates belongs to fld. It can
/// wait on a Keychain prompt (a reinstalled fld is a new program to macOS),
/// which is why fld calls it off the async runtime.
pub fn ensure_secrets() -> Result<()> {
    let _only = lock_settings()?;
    let store = crate::secrets::Store::current();
    let cfg = Config::load()?.unwrap_or_else(|| Config::new(DEFAULT_PORT));
    let legacy = cfg.legacy_tokens();
    let (mut s, mut changed) = match store.load()? {
        Some(s) => (s, false),
        None => (crate::secrets::Secrets::default(), true),
    };
    for c in &cfg.clients {
        if !s.tokens.contains_key(&c.name) {
            let token = match legacy.get(&c.name) {
                Some(t) => t.clone(),
                None => new_token()?,
            };
            s.tokens.insert(c.name.clone(), token);
            changed = true;
        }
    }
    if changed {
        store.save(&s)?;
    }
    // Only once the store holds them: rewriting the file drops its tokens.
    if !legacy.is_empty() {
        cfg.save()?;
        tp_core::log_info!(
            "mcp http: moved {} client token(s) out of {} into {}",
            legacy.len(),
            config_path().display(),
            store.describe()
        );
    }
    if let crate::secrets::Store::File(_) = store {
        tp_core::log_warn!(
            "mcp http: the client tokens are in {} — any program running as you \
             can read them. The Keychain is used only by an fl/fld signed with a team \
             identity (install.sh: FLOONET_SIGN_IDENTITY).",
            store.describe()
        );
    }
    Ok(())
}

impl HttpClient {
    /// The address this client's messages carry, and where replies to it land.
    pub fn address(&self, machine_id: &str) -> String {
        format!("{machine_id}/http/{}", self.name)
    }
}

/// 32 bytes from the OS, as hex.
pub fn new_token() -> Result<String> {
    use std::io::Read as _;
    let mut raw = [0u8; TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .context("read /dev/urandom")?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// A name that is safe as the last segment of an address.
pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Every interface unless one address was chosen, because the caller is on
/// another host: loopback would make the feature unreachable by construction.
/// Choosing one (a VPN interface's, say) keeps it off every other network the
/// machine joins. The token is the gate either way.
pub fn bind_addr(bind: Option<IpAddr>, port: u16) -> SocketAddr {
    SocketAddr::from((bind.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)), port))
}

/// This machine's non-loopback, non-link-local IPv4 addresses, for the URL the
/// operator hands to the client.
pub fn lan_ipv4s() -> Vec<Ipv4Addr> {
    let Ok(out) = std::process::Command::new("ifconfig").arg("-a").output() else {
        return Vec::new();
    };
    parse_ifconfig(&String::from_utf8_lossy(&out.stdout))
}

fn parse_ifconfig(text: &str) -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("inet") {
            continue;
        }
        if let Some(ip) = words.next().and_then(|w| w.parse::<Ipv4Addr>().ok()) {
            if !ip.is_loopback() && !ip.is_link_local() && !found.contains(&ip) {
                found.push(ip);
            }
        }
    }
    found
}

/// Equal-time comparison: the loop runs to the end whatever the first
/// difference is, so response time does not say how much of a guess matched.
fn token_matches(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = (given.len() ^ expected.len()) as u8;
    for (i, e) in expected.iter().enumerate() {
        diff |= given.get(i).copied().unwrap_or(0) ^ e;
    }
    diff == 0
}

#[derive(Clone)]
struct HttpState {
    machine_id: Arc<str>,
    in_flight: Arc<Semaphore>,
    rt: tokio::runtime::Handle,
}

/// What the auth middleware decided the caller is.
#[derive(Clone)]
struct Client {
    caller: Caller,
    /// What it was admitted with, to ask again during a batch.
    token: String,
}

/// The client `given` admits right now. The setting and the tokens are read
/// every time, so `remove`, `rotate` and `off` act at once. Blocking: a
/// Keychain read is.
fn client_of(given: &str) -> Option<HttpClient> {
    let loaded = || -> Result<Option<Config>> {
        let Some(mut cfg) = Config::load()? else {
            return Ok(None);
        };
        if !cfg.enabled {
            return Ok(None);
        }
        match crate::secrets::Store::current().load()? {
            Some(s) => cfg.fill_tokens(&s),
            None => cfg.clients.iter_mut().for_each(|c| c.token.clear()),
        }
        Ok(Some(cfg))
    };
    match loaded() {
        // Compared even when nothing was given, so a missing token and a wrong
        // one take the same path.
        Ok(cfg) => cfg?.client_with_token(given).cloned(),
        Err(e) => {
            tp_core::log_warn!("mcp http: cannot read its setting or tokens: {e:#}");
            None
        }
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response()
}

/// The gate for every request, whatever its method or path. The setting is read
/// per request, so `rotate` and `off` end access at once rather than at the
/// next restart, which is when a revoked token would otherwise still work.
async fn authenticate(State(st): State<HttpState>, mut req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
        })
        .unwrap_or("")
        .to_string();
    let g = given.clone();
    let client = match tokio::task::spawn_blocking(move || client_of(&g)).await {
        Ok(Some(c)) => c,
        Ok(None) => return unauthorized(),
        Err(e) => {
            tp_core::log_warn!("mcp http: token check failed: {e}");
            return unauthorized();
        }
    };
    req.extensions_mut().insert(Client {
        caller: Caller::Http {
            address: client.address(&st.machine_id),
            name: client.name.clone(),
        },
        token: given,
    });
    next.run(req).await
}

fn rpc_error(status: StatusCode, id: Value, code: i32, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            .to_string(),
    )
        .into_response()
}

async fn method_not_allowed() -> Response {
    // No server-initiated stream and no session to end.
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

async fn post_mcp(
    State(st): State<HttpState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // A browser names its page in `Origin`; an MCP client does not. Refusing it
    // is the spec's DNS-rebinding guard, and the token would stop it anyway.
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim()
                .to_ascii_lowercase()
                .starts_with("application/json")
        });
    if !is_json {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                mcp::parse_error(&e).to_string(),
            )
                .into_response()
        }
    };
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let Ok(permit) = st.in_flight.clone().try_acquire_owned() else {
        return rpc_error(StatusCode::SERVICE_UNAVAILABLE, id, -32000, "server busy");
    };

    // The tools are synchronous (SQLite, transcript scans, `block_on` for the
    // peer fan-out), so each message runs on a blocking thread.
    let rt = st.rt.clone();
    let work = tokio::task::spawn_blocking(move || {
        let _held = permit;
        mcp::handle_body(&rt, &client.caller, &value, || {
            client_of(&client.token).is_some()
        })
    });
    match tokio::time::timeout(CALL_TIMEOUT, work).await {
        Ok(Ok(Some(reply))) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            reply.to_string(),
        )
            .into_response(),
        // Notifications and responses: accepted, nothing to say.
        Ok(Ok(None)) => StatusCode::ACCEPTED.into_response(),
        Ok(Err(e)) => {
            tp_core::log_error!("mcp http: a tool call panicked: {e}");
            rpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                id,
                -32603,
                "internal error",
            )
        }
        Err(_) => rpc_error(StatusCode::GATEWAY_TIMEOUT, id, -32000, "timed out"),
    }
}

fn router(st: HttpState) -> Router {
    Router::new()
        .route(
            "/mcp",
            post(post_mcp)
                .get(method_not_allowed)
                .delete(method_not_allowed),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(st.clone(), authenticate))
        .with_state(st)
}

/// Bind and serve in the background. The bind is synchronous so a failure is
/// returned to the caller, which logs it and carries on.
pub fn serve(machine_id: &str, addr: SocketAddr) -> std::io::Result<SocketAddr> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let app = router(HttpState {
        machine_id: machine_id.into(),
        in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
        rt: tokio::runtime::Handle::current(),
    });
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tp_core::log_error!("mcp http: the listener stopped serving: {e}");
        }
    });
    Ok(bound)
}

/// How long to wait before trying a bind that failed again.
const BIND_RETRY: Duration = Duration::from_secs(30);

/// What `fld` calls at startup. Never fails the daemon: a closed setting, an
/// unreadable one, a secret store it cannot open and a port already taken each
/// log and return.
///
/// The secret store is opened first (`ensure_secrets`), off the runtime: on a
/// newly installed fld the Keychain asks the user before letting it read its
/// own item, and nothing is served until the tokens are in place.
///
/// A bind that fails is tried again every `BIND_RETRY`: an address chosen with
/// `--bind` belongs to an interface (a VPN's) that can come up after `fld`
/// does, and giving up would leave the listener down until someone restarts
/// the daemon by hand.
pub fn start_if_enabled(machine_id: &str) {
    match Config::load() {
        Ok(Some(cfg)) if cfg.enabled => {
            let names: Vec<String> = cfg.clients.iter().map(|c| c.name.clone()).collect();
            let who = format!("{} client(s): {}", names.len(), names.join(", "));
            let addr = cfg.bind_addr();
            let machine_id = machine_id.to_string();
            tokio::spawn(async move {
                match tokio::task::spawn_blocking(ensure_secrets).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tp_core::log_warn!(
                            "mcp http stays down: cannot open its secret store ({}): {e:#}",
                            crate::secrets::Store::current().describe()
                        );
                        return;
                    }
                    Err(e) => {
                        tp_core::log_warn!("mcp http stays down: {e}");
                        return;
                    }
                };
                loop {
                    match serve(&machine_id, addr) {
                        Ok(bound) => {
                            tp_core::log_info!(
                                "mcp http serving on {bound} for {who} — plain HTTP, bearer tokens"
                            );
                            return;
                        }
                        Err(e) => tp_core::log_warn!(
                            "mcp http cannot bind {addr}: {e} — retrying every {}s; the rest of \
                             the daemon is unaffected",
                            BIND_RETRY.as_secs()
                        ),
                    }
                    tokio::time::sleep(BIND_RETRY).await;
                    // Re-read: it may have been turned off or moved while this
                    // waited.
                    match Config::load() {
                        Ok(Some(c)) if c.enabled && c.bind_addr() == addr => {}
                        _ => return,
                    }
                }
            });
        }
        Ok(_) => tp_core::log_info!(
            "mcp http CLOSED — no MCP client can reach this machine over HTTP. Turn it \
             on with `fl mcp-http on`."
        ),
        Err(e) => tp_core::log_warn!("mcp http stays down: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_binds_every_interface_not_loopback() {
        let a = bind_addr(None, 47401);
        assert_eq!(a.ip(), Ipv4Addr::UNSPECIFIED);
        assert!(!a.ip().is_loopback());
        assert_eq!(a.port(), 47401);
    }

    #[test]
    fn a_chosen_address_is_the_only_one_bound() {
        let ip: IpAddr = "100.64.0.7".parse().unwrap();
        assert_eq!(bind_addr(Some(ip), 47401), SocketAddr::new(ip, 47401));
    }

    /// A setting written before `clients` existed keeps its one client and
    /// token, so upgrading does not cut an already-configured client off.
    #[test]
    fn the_one_client_layout_reads_as_a_client() {
        let old = r#"{"enabled":true,"port":47401,"name":"langalpha","token":"aa11"}"#;
        let cfg = Config::parse(old).unwrap();
        assert_eq!(
            cfg.clients,
            vec![HttpClient {
                name: "langalpha".into(),
                token: "aa11".into()
            }]
        );
        let written = serde_json::to_value(&cfg).unwrap();
        assert!(
            written.get("token").is_none() && written.get("name").is_none(),
            "{written}"
        );
    }

    #[test]
    fn a_token_names_its_own_client_and_no_other() {
        let mut cfg = Config::new(47401);
        cfg.clients.push(HttpClient {
            name: "langalpha".into(),
            token: "t-one".into(),
        });
        cfg.clients.push(HttpClient {
            name: "iphone".into(),
            token: "t-two".into(),
        });
        assert_eq!(cfg.client_with_token("t-two").unwrap().name, "iphone");
        assert_eq!(cfg.client_with_token("t-one").unwrap().name, "langalpha");
        assert!(cfg.client_with_token("t-thr").is_none());
        assert!(cfg.client_with_token("").is_none());
    }

    #[test]
    fn a_token_compares_equal_only_to_itself() {
        assert!(token_matches(b"abcdef", b"abcdef"));
        assert!(!token_matches(b"abcdeg", b"abcdef"));
        assert!(!token_matches(b"abcde", b"abcdef"));
        assert!(!token_matches(b"abcdefg", b"abcdef"));
        assert!(!token_matches(b"", b"abcdef"));
    }

    #[test]
    fn a_new_token_is_64_hex_characters_and_differs_each_time() {
        let a = new_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, new_token().unwrap());
    }

    #[test]
    fn names_are_one_safe_address_segment() {
        assert!(valid_name("langalpha"));
        assert!(valid_name("pod-1_a"));
        for bad in ["", "a/b", "a b", "ü", &"x".repeat(33)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_routable_addresses_are_offered_as_the_url_host() {
        let text = "lo0: flags=8049<UP>\n\tinet 127.0.0.1 netmask 0xff000000\n\
                    en0: flags=8863<UP>\n\tinet6 fe80::1%en0 prefixlen 64\n\
                    \tinet 192.0.2.7 netmask 0xffffff00 broadcast 192.0.2.255\n\
                    en1: flags=8863<UP>\n\tinet 169.254.9.9 netmask 0xffff0000\n\
                    \tinet 192.0.2.7 netmask 0xffffff00\n";
        assert_eq!(parse_ifconfig(text), vec![Ipv4Addr::new(192, 0, 2, 7)]);
    }

    /// The budget is what ends a slow search, so the HTTP wait has to outlast
    /// it, with room for the file being read when the clock runs out.
    #[test]
    fn the_call_timeout_outlasts_the_search_budget() {
        assert!(
            CALL_TIMEOUT >= mcp::HTTP_SEARCH_BUDGET + Duration::from_secs(30),
            "{CALL_TIMEOUT:?} vs {:?}",
            mcp::HTTP_SEARCH_BUDGET
        );
    }
}
