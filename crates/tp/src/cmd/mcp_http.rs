#![allow(clippy::print_stdout)]
//! `fl mcp-http`: switch the MCP-over-HTTP listener on `fld` on and off, and
//! manage its clients and their tokens.
//!
//! The setting (on/off, port, address, client names) lives in
//! `~/.teleport/mcp-http.json`. The tokens do not: they are in fld's secret
//! store (`crate::secrets`), on macOS a Keychain item fld owns, so changing or
//! showing one makes macOS ask the user first. Answer "Allow", never "Always
//! Allow": an agent can run `fl` as well as you can, and the prompt is what
//! stops it from reading or replacing a phone's token.
//!
//! `fld` binds at startup, so a port or address change needs a restart, while
//! `off`, `add`, `remove` and `rotate` are read per request and act at once.

use crate::mcp_http::{self, Config, HttpClient};
use crate::secrets::Store;
use anyhow::{bail, Context, Result};

pub const RESTART: &str = "launchctl kickstart -k gui/$(id -u)/io.teleport.tpd";

fn check_name(name: &str) -> Result<()> {
    if !mcp_http::valid_name(name) {
        bail!("name {name:?} must be 1-32 letters, digits, '-' or '_': it becomes the last segment of the client's address");
    }
    Ok(())
}

/// Give `name` a fresh token in the secret store, returning it; `None` when
/// the store does not exist yet (fld creates it, and then a token for every
/// configured client, the next time it starts with MCP over HTTP on).
fn issue_token(store: &Store, name: &str) -> Result<Option<String>> {
    if matches!(store, Store::Keychain) && store.load()?.is_none() {
        return Ok(None);
    }
    let token = mcp_http::new_token()?;
    let t = token.clone();
    let name = name.to_string();
    store.update(move |s| {
        s.tokens.insert(name, t);
        Ok(())
    })?;
    Ok(Some(token))
}

pub fn run_mcp_http_on(
    port: Option<u16>,
    name: Option<String>,
    bind: Option<String>,
) -> Result<()> {
    let _only = mcp_http::lock_settings()?;
    if let Some(n) = &name {
        check_name(n)?;
    }
    let mut cfg = Config::load_to_change()?.unwrap_or_else(|| Config::new(mcp_http::DEFAULT_PORT));
    cfg.enabled = true;
    if let Some(p) = port {
        cfg.port = p;
    }
    match bind.as_deref() {
        None => {}
        Some("all") => cfg.bind = None,
        Some(ip) => {
            cfg.bind = Some(ip.parse().with_context(|| {
                format!("--bind {ip:?} is not an IP address (or `all` for every interface)")
            })?)
        }
    }
    // Tokens are kept across off/on, so a client configured once keeps
    // working. A name not yet known is a new client; with no name, the first
    // `on` creates the default one and later ones leave the clients alone.
    let wanted = name.or_else(|| {
        cfg.clients
            .is_empty()
            .then(|| mcp_http::DEFAULT_NAME.to_string())
    });
    let store = Store::current();
    let mut issued = None;
    if let Some(n) = &wanted {
        if cfg.client(n).is_none() {
            issued = issue_token(&store, n)?;
            cfg.clients.push(HttpClient {
                name: n.clone(),
                token: issued.clone().unwrap_or_default(),
            });
        }
    }
    cfg.save()?;
    println!("MCP over HTTP ENABLED — {}", cfg.bind_addr());
    print_connection(&cfg, wanted.as_deref(), issued.is_some())?;
    let pending = wanted
        .as_deref()
        .and_then(|n| cfg.client(n))
        .is_some_and(|c| c.token.is_empty());
    if issued.is_none() && pending && matches!(store, Store::Keychain) && store.load()?.is_none() {
        print_token_pending();
    }
    println!();
    println!("  PLAIN HTTP, no TLS: anyone who can read the network between this");
    println!("  machine and the client reads the token and every message. Use it");
    println!("  on a network you trust.");
    println!("  A client can message live sessions here (floo_ask / floo_note), and");
    println!("  the text it sends is read by an agent that may act on it. It can also");
    println!("  read what tools printed (floo_turns detail: \"full\").");
    println!("  Takes effect when fld restarts (it binds at startup):");
    println!("    {RESTART}");
    Ok(())
}

fn print_token_pending() {
    println!("  token:      not issued yet — fld creates its key store and the token when it");
    println!(
        "              restarts with MCP over HTTP on; then `fl mcp-http status --show-token`"
    );
}

pub fn run_mcp_http_add(name: String) -> Result<()> {
    let _only = mcp_http::lock_settings()?;
    check_name(&name)?;
    let mut cfg = Config::load_to_change()?.unwrap_or_else(|| Config::new(mcp_http::DEFAULT_PORT));
    if cfg.client(&name).is_some() {
        bail!("there is already a client named {name:?} — `fl mcp-http rotate {name}` replaces its token");
    }
    let issued = issue_token(&Store::current(), &name)?;
    cfg.clients.push(HttpClient {
        name: name.clone(),
        token: issued.clone().unwrap_or_default(),
    });
    cfg.save()?;
    match issued {
        Some(_) => println!("client {name:?} added — its token works at once, no restart needed."),
        None => println!("client {name:?} added."),
    }
    print_connection(&cfg, Some(&name), true)?;
    if !cfg.enabled {
        println!("  MCP over HTTP is OFF: `fl mcp-http on` turns it on.");
    }
    Ok(())
}

pub fn run_mcp_http_remove(name: String) -> Result<()> {
    let _only = mcp_http::lock_settings()?;
    let Some(mut cfg) = Config::load_to_change()? else {
        bail!("MCP over HTTP was never enabled");
    };
    let before = cfg.clients.len();
    cfg.clients.retain(|c| c.name != name);
    if cfg.clients.len() == before {
        bail!("no client named {name:?}; `fl mcp-http status` lists them");
    }
    // The token goes first: a client left in the file without one can never
    // authenticate, while one dropped from the file but left in the store
    // would be one `add` away from working again with its old token.
    let store = Store::current();
    if store.load()?.is_some() {
        let n = name.clone();
        store.update(move |s| {
            s.tokens.remove(&n);
            Ok(())
        })?;
    }
    cfg.save()?;
    println!("client {name:?} removed — its token stops working immediately.");
    Ok(())
}

pub fn run_mcp_http_off() -> Result<()> {
    let _only = mcp_http::lock_settings()?;
    match Config::load_to_change()? {
        Some(mut cfg) => {
            cfg.enabled = false;
            cfg.save()?;
        }
        None => {
            println!("MCP over HTTP was never enabled.");
            return Ok(());
        }
    }
    println!("MCP over HTTP disabled — requests are refused from now on.");
    println!("  The tokens are kept (`fl mcp-http rotate` replaces one). The socket closes");
    println!("  when fld restarts:");
    println!("    {RESTART}");
    Ok(())
}

pub fn run_mcp_http_rotate(name: Option<String>) -> Result<()> {
    let _only = mcp_http::lock_settings()?;
    let Some(mut cfg) = Config::load_to_change()? else {
        bail!("MCP over HTTP was never enabled — run `fl mcp-http on` first");
    };
    let name = match name {
        Some(n) => n,
        None if cfg.clients.len() == 1 => cfg.clients[0].name.clone(),
        None => {
            let names: Vec<&str> = cfg.clients.iter().map(|c| c.name.as_str()).collect();
            bail!(
                "which client? `fl mcp-http rotate <name>`, one of: {}",
                names.join(", ")
            );
        }
    };
    if cfg.client(&name).is_none() {
        bail!("no client named {name:?}; `fl mcp-http status` lists them");
    }
    let store = Store::current();
    if matches!(store, Store::Keychain) && store.load()?.is_none() {
        bail!(
            "fld has not created its key store yet; restart it ({RESTART}) with MCP over \
             HTTP on, and it issues every client a token"
        );
    }
    let token = issue_token(&store, &name)?.unwrap_or_default();
    if let Some(c) = cfg.clients.iter_mut().find(|c| c.name == name) {
        c.token = token;
    }
    println!(
        "token for {name:?} replaced — the old one stops working immediately, no restart needed."
    );
    print_connection(&cfg, Some(&name), true)
}

pub fn run_mcp_http_status(show_token: bool) -> Result<()> {
    let store = Store::current();
    match Config::load()? {
        Some(mut cfg) if cfg.enabled => {
            println!("MCP over HTTP is ON — {}", cfg.bind_addr());
            if show_token {
                // The one read of every token, so the Keychain asks first.
                match store.load()? {
                    Some(s) => cfg.fill_tokens(&s),
                    None => print_token_pending(),
                }
            }
            print_connection(&cfg, None, show_token)?;
            if !show_token {
                println!("  (tokens hidden; `fl mcp-http status --show-token` prints them)");
            }
            print_store(&store);
        }
        Some(cfg) => {
            println!("MCP over HTTP is OFF (configured: {}).", cfg.bind_addr());
            println!("  Turn it on with `fl mcp-http on`.");
        }
        None => {
            println!("MCP over HTTP is OFF — never enabled. This is the default.");
            println!(
                "  `fl mcp-http on` turns it on (port {} unless --port).",
                mcp_http::DEFAULT_PORT
            );
        }
    }
    Ok(())
}

/// Where the tokens are kept.
fn print_store(store: &Store) {
    println!("  tokens:     {}", store.describe());
}

/// The URL, and one client's address and token, or every client's when
/// `only` is `None`. A token is printed only when `show_token` and known.
fn print_connection(cfg: &Config, only: Option<&str>, show_token: bool) -> Result<()> {
    let hosts: Vec<String> = match cfg.bind {
        Some(ip) => vec![ip.to_string()],
        None => {
            let ips = mcp_http::lan_ipv4s();
            if ips.is_empty() {
                vec!["<this-machine's-LAN-address>".to_string()]
            } else {
                ips.iter().map(ToString::to_string).collect()
            }
        }
    };
    for h in &hosts {
        println!("  URL:        http://{h}:{}/mcp", cfg.port);
    }
    println!("  transport:  streamable-http (a JSON POST per message)");
    let machine = crate::machine_id()?;
    for c in cfg
        .clients
        .iter()
        .filter(|c| only.is_none_or(|n| n == c.name))
    {
        println!("  client:     {}", c.address(&machine));
        if show_token && !c.token.is_empty() {
            println!("  header:");
            println!("  Authorization: Bearer {}", c.token);
        }
    }
    Ok(())
}
