//! fld's secrets: the MCP-over-HTTP clients' bearer tokens.
//!
//! On macOS they are ONE generic-password item in the login Keychain
//! (service `floonet.fld`, account `secrets`). fld creates it, so the Keychain
//! lets fld read it silently and asks the user before any other program does:
//! `fl mcp-http add`, `rotate`, `remove` and `status --show-token` each show
//! that prompt, which is the point. Agents run as the same user and can read
//! every file, so a file would protect nothing.
//!
//! The Keychain lets any program DELETE an item without asking, and create a
//! new one. Whoever does cannot learn the tokens it held, only replace them,
//! which cuts every configured client off: it shows, it does not hide.
//!
//! `FLOONET_SECRETS_FILE` names a file to use instead (0600); debug builds,
//! binaries not signed with a team identity, and platforms without a Keychain
//! use `~/.teleport/secrets.json`. A file protects nothing against the same
//! user.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const KEYCHAIN_SERVICE: &str = "floonet.fld";
pub const KEYCHAIN_ACCOUNT: &str = "secrets";

/// Every client's token, by client name.
#[derive(Clone, Default)]
pub struct Secrets {
    pub tokens: BTreeMap<String, String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("tokens", &self.tokens.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Secrets {
    fn to_json(&self) -> String {
        serde_json::json!({ "v": 2, "tokens": self.tokens }).to_string()
    }

    /// Fields other than `tokens` are ignored: an item written by the version
    /// that also kept a signing key there still reads.
    fn from_json(raw: &[u8]) -> Result<Secrets> {
        let v: serde_json::Value = serde_json::from_slice(raw).context("secrets are not JSON")?;
        let tokens = v["tokens"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, t)| t.as_str().map(|t| (k.clone(), t.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Secrets { tokens })
    }
}

/// Where the secrets live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Store {
    Keychain,
    File(PathBuf),
}

impl Store {
    pub fn current() -> Store {
        if let Some(p) = std::env::var_os("FLOONET_SECRETS_FILE").filter(|p| !p.is_empty()) {
            return Store::File(PathBuf::from(p));
        }
        // Debug builds are what the test suites run, with a temporary HOME; a
        // test fld reading the real Keychain item would put a prompt on the
        // user's screen. Only a release build, the one installed, uses it,
        // and only when it is signed with a team identity (see
        // `signed_by_a_team`).
        if cfg!(target_os = "macos") && !cfg!(debug_assertions) && signed_by_a_team() {
            Store::Keychain
        } else {
            Store::File(tp_db::teleport_dir().join("secrets.json"))
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Store::Keychain => format!(
                "the macOS Keychain (item {KEYCHAIN_SERVICE} / {KEYCHAIN_ACCOUNT}, readable silently by fld only)"
            ),
            Store::File(p) => format!("{} (a file: protects nothing against your own user)", p.display()),
        }
    }

    /// `None` when nothing has been stored yet. Reading the Keychain item from
    /// any program but fld makes macOS ask the user first, and this call waits
    /// for the answer.
    pub fn load(&self) -> Result<Option<Secrets>> {
        let raw = match self {
            Store::File(p) => match std::fs::read(p) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
            },
            Store::Keychain => match keychain::get()? {
                Some(b) => b,
                None => return Ok(None),
            },
        };
        Secrets::from_json(&raw).map(Some)
    }

    /// Write `s`, creating the store when it is absent. A Keychain item created
    /// here belongs to the program creating it, which is why only fld creates
    /// it (`Store::save_existing` is what everything else calls).
    pub fn save(&self, s: &Secrets) -> Result<()> {
        let raw = s.to_json();
        match self {
            Store::File(p) => write_private(p, raw.as_bytes()),
            Store::Keychain => keychain::set(raw.as_bytes()),
        }
    }

    /// Change secrets that already exist: `fl`'s way in. Refused when the
    /// Keychain item is absent, because creating it from `fl` would make `fl`
    /// its owner and fld would need the user's permission to read it.
    pub fn update(&self, change: impl FnOnce(&mut Secrets) -> Result<()>) -> Result<Secrets> {
        let mut s = match self.load()? {
            Some(s) => s,
            None if matches!(self, Store::File(_)) => Secrets::default(),
            None => bail!(
                "fld has not created its key store in the Keychain yet. It does when \
                 MCP over HTTP is on and fld starts: run `fl mcp-http on`, restart fld \
                 ({}), and run this again",
                crate::cmd::mcp_http::RESTART
            ),
        };
        change(&mut s)?;
        self.save(&s)?;
        Ok(s)
    }
}

/// Whether this executable is code-signed with a team identity.
///
/// The Keychain names the programs allowed to read an item by their code
/// signature, and an unsigned (ad-hoc) binary is named by the hash of its
/// bytes. Every rebuild is then a stranger: a reinstalled fld cannot read the
/// item it created, and when `fl` changes the item macOS hands it to `fl`'s
/// hash alone, locking fld out ("An invalid record was encountered"). Signed
/// by a team, `fl` and `fld` are named by that team and keep their access
/// across rebuilds. Unsigned, the Keychain cannot work, so it is not used.
fn signed_by_a_team() -> bool {
    static SIGNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SIGNED.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(out) = std::process::Command::new("codesign")
            .args(["-dv", "--verbose=1"])
            .arg(&exe)
            .output()
        else {
            return false;
        };
        // codesign reports on stderr.
        let text = String::from_utf8_lossy(&out.stderr);
        team_of(&text).is_some()
    })
}

/// The `TeamIdentifier` in `codesign -dv` output, when one is set.
fn team_of(codesign_output: &str) -> Option<&str> {
    codesign_output
        .lines()
        .find_map(|l| l.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "not set")
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = path.parent().context("secrets path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".secrets.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::{KEYCHAIN_ACCOUNT, KEYCHAIN_SERVICE};
    use anyhow::{Context, Result};

    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    pub fn get() -> Result<Option<Vec<u8>>> {
        match security_framework::passwords::get_generic_password(
            KEYCHAIN_SERVICE,
            KEYCHAIN_ACCOUNT,
        ) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(e).context("read fld's secrets from the Keychain"),
        }
    }

    pub fn set(bytes: &[u8]) -> Result<()> {
        security_framework::passwords::set_generic_password(
            KEYCHAIN_SERVICE,
            KEYCHAIN_ACCOUNT,
            bytes,
        )
        .context("write fld's secrets to the Keychain")
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    use anyhow::{bail, Result};
    pub fn get() -> Result<Option<Vec<u8>>> {
        bail!("no Keychain on this platform; set FLOONET_SECRETS_FILE")
    }
    pub fn set(_: &[u8]) -> Result<()> {
        bail!("no Keychain on this platform; set FLOONET_SECRETS_FILE")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Keychain item on an installed machine was written by the version
    /// that also stored a signing seed; it must still read.
    #[test]
    fn an_item_with_the_old_signing_seed_still_reads() {
        let old = r#"{"v":1,"signing_seed":"00","tokens":{"iphone":"t"}}"#;
        assert_eq!(
            Secrets::from_json(old.as_bytes()).unwrap().tokens["iphone"],
            "t"
        );
    }

    #[test]
    fn only_a_team_signature_counts() {
        assert_eq!(
            team_of("Identifier=io.floonet.fld\nTeamIdentifier=C4UUM4W7PR\n"),
            Some("C4UUM4W7PR")
        );
        assert_eq!(team_of("Signature=adhoc\nTeamIdentifier=not set\n"), None);
        assert_eq!(team_of("Signature=adhoc\n"), None);
    }

    #[test]
    fn secrets_round_trip_through_a_file_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::File(dir.path().join("s.json"));
        assert!(store.load().unwrap().is_none());
        store
            .update(|s| {
                s.tokens.insert("iphone".into(), "t1".into());
                Ok(())
            })
            .unwrap();
        let back = store.load().unwrap().unwrap();
        assert_eq!(back.tokens["iphone"], "t1");
        let mode = std::fs::metadata(dir.path().join("s.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(
            !format!("{back:?}").contains("t1"),
            "Debug must not print tokens"
        );
    }
}
