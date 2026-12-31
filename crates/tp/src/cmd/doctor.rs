#![allow(clippy::print_stdout)]
//! `fl doctor`: is everything connected, and if not, what to do next.
//!
//! It must not go stale, so it reads no harness's configuration: those formats
//! change without telling us. It reports what happened. A session that
//! registered proves the hooks run, whatever the harness calls trusting them
//! this month; with no session open there is nothing to go by, and it says so.
//! Which runtimes there are comes from the descriptors, never from a list here.
//!
//! It only looks: nothing is started, stopped or changed, and nothing it does
//! raises a permission prompt.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Good,
    /// Something for a person to do.
    Attention,
    /// Nothing seen that would settle it.
    Unknown,
    /// Not on this machine, so not a gap.
    Absent,
}

#[derive(Debug, PartialEq, Eq)]
struct Check {
    state: State,
    what: String,
    found: String,
    next: Option<String>,
}

impl Check {
    fn new(state: State, what: &str, found: impl Into<String>, next: Option<&str>) -> Self {
        Self {
            state,
            what: what.into(),
            found: found.into(),
            next: next.map(Into::into),
        }
    }
}

pub fn run_doctor() -> Result<()> {
    let app = crate::app()?;
    let processes = processes();

    let daemon = super::reach::ask_daemon("daemon.status", &serde_json::json!({}))
        .and_then(|v| v["version"].as_str().map(String::from));
    let mut checks = vec![
        service(daemon.as_deref(), tp_core::VERSION_LINE),
        panel(&processes),
        on_path(
            std::env::current_exe().ok().as_deref(),
            first_on_path("fl").as_deref(),
        ),
    ];

    let live: Vec<(String, String)> = app
        .live()?
        .into_iter()
        .filter_map(|r| {
            let runtime = r.row.session_id.split('/').nth(1)?.to_string();
            Some((runtime, r.row.source))
        })
        .collect();
    for rt in tp_ingest::adapter::all_runtimes() {
        let count = |scan: bool| {
            live.iter()
                .filter(|(id, source)| *id == rt.id && (source == "scan") == scan)
                .count()
        };
        checks.push(runtime(
            &rt.name,
            rt.root.exists(),
            // Rows are the daemon's work; without it they say nothing.
            daemon.is_some().then(|| (count(false), count(true))),
        ));
    }

    checks.push(mail(&app.unread_after_wake()?, tp_core::now_ms()));

    let installed = std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok());
    checks.push(old_tools(&processes, installed));

    let width = checks
        .iter()
        .map(|c| c.what.chars().count())
        .max()
        .unwrap_or(0);
    for c in &checks {
        let mark = match c.state {
            State::Good => "\u{2713}",
            State::Attention => "!",
            State::Unknown => "?",
            State::Absent => "-",
        };
        println!("{mark} {:width$}  {}", c.what, c.found);
        if let Some(next) = &c.next {
            println!("  {:width$}  \u{2192} {next}", "");
        }
    }
    let todo = checks
        .iter()
        .filter(|c| c.state == State::Attention)
        .count();
    println!();
    match todo {
        0 => println!("Nothing needs attention."),
        n => println!("{n} to look at, marked with !"),
    }
    Ok(())
}

/// Sessions that were woken and never read what for. A turn may simply still be
/// running, so only one that has had a while counts.
fn mail(unread: &[tp_db::reach::UnreadAfterWake], now: tp_core::Millis) -> Check {
    const A_WHILE_MS: i64 = 10 * 60 * 1000;
    let late: Vec<_> = unread
        .iter()
        .filter(|u| u.given_up || now - u.last_wake >= A_WHILE_MS)
        .collect();
    if late.is_empty() {
        return Check::new(State::Good, "mail", "no session has missed a wake", None);
    }
    let named: Vec<String> = late
        .iter()
        .map(|u| {
            let mut id = u.session_id.splitn(3, '/').skip(1);
            let (runtime, native) = (id.next().unwrap_or("?"), id.next().unwrap_or("?"));
            let short: String = native.chars().take(8).collect();
            format!("{runtime} {short} ({})", u.messages)
        })
        .collect();
    Check::new(
        State::Attention,
        "mail",
        format!("woken, and has not read it: {}", named.join(", ")),
        Some("look at that session, and have it check its floonet inbox"),
    )
}

fn service(running: Option<&str>, ours: &str) -> Check {
    const RESTART: &str = "launchctl kickstart -k gui/$(id -u)/io.teleport.tpd";
    let what = "background service";
    let Some(theirs) = running else {
        return Check::new(
            State::Attention,
            what,
            "fld is not answering: nothing is discovered or indexed",
            Some(&format!("{RESTART}   (or run install.sh again)")),
        );
    };
    match tp_core::compare_builds(theirs, ours) {
        tp_core::BuildMatch::Same => Check::new(State::Good, what, theirs, None),
        tp_core::BuildMatch::Different => Check::new(
            State::Attention,
            what,
            format!("running {theirs}, but fl is {ours}"),
            Some(RESTART),
        ),
        tp_core::BuildMatch::Unknown => Check::new(
            State::Unknown,
            what,
            format!("running {theirs}; built from uncommitted code, so it cannot be compared"),
            None,
        ),
    }
}

fn panel(processes: &[Process]) -> Check {
    let running = processes
        .iter()
        .any(|p| p.command.ends_with("/FloonetPanel"));
    if running {
        Check::new(State::Good, "menu bar panel", "running", None)
    } else {
        Check::new(
            State::Attention,
            "menu bar panel",
            "not running: sessions in iTerm2 and Terminal.app cannot be woken for \
             messages from a phone or a background job",
            Some("open /Applications/FloonetPanel.app"),
        )
    }
}

fn on_path(this: Option<&Path>, found: Option<&Path>) -> Check {
    let what = "fl on PATH";
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    match (this, found) {
        (_, None) => Check::new(
            State::Attention,
            what,
            "not found by name (hooks use the full path and still work)",
            Some("add ~/.local/bin to PATH in your shell profile"),
        ),
        (Some(this), Some(found)) if real(this) != real(found) => Check::new(
            State::Attention,
            what,
            format!(
                "typing fl runs {}, not this one ({})",
                found.display(),
                this.display()
            ),
            Some("remove the other copy, or put this one's folder first in PATH"),
        ),
        (_, Some(found)) => Check::new(State::Good, what, found.display().to_string(), None),
    }
}

/// `sessions` is (registered, running but never registered).
fn runtime(name: &str, present: bool, sessions: Option<(usize, usize)>) -> Check {
    let plural = |n: usize| if n == 1 { "session" } else { "sessions" };
    match sessions {
        _ if !present => Check::new(State::Absent, name, "not used on this machine", None),
        None => Check::new(
            State::Unknown,
            name,
            "cannot tell while the background service is not answering",
            None,
        ),
        Some((0, 0)) => Check::new(
            State::Unknown,
            name,
            "no session is open, so there is nothing to go by",
            Some("open one, then run fl doctor again"),
        ),
        Some((n, 0)) => Check::new(
            State::Good,
            name,
            format!("{n} {} registered", plural(n)),
            None,
        ),
        Some((n, silent)) => Check::new(
            State::Attention,
            name,
            format!(
                "{silent} open {} not registered, {n} registered",
                plural(silent)
            ),
            Some(
                "in a new session, allow floonet's hooks to run if it asks; if it does not ask, \
                 run install.sh again. Sessions opened before the install need reopening",
            ),
        ),
    }
}

/// Tool servers started before this binary was installed. A session starts one
/// and keeps it, so it goes on running the build it began with.
fn old_tools(processes: &[Process], installed: Option<Duration>) -> Check {
    let what = "tools in open sessions";
    let servers: Vec<&Process> = processes.iter().filter(|p| p.is_tool_server()).collect();
    let Some(installed) = installed else {
        return Check::new(
            State::Unknown,
            what,
            "cannot tell when fl was installed",
            None,
        );
    };
    if servers.is_empty() {
        return Check::new(State::Unknown, what, "none running", None);
    }
    let old = servers.iter().filter(|p| p.age > installed).count();
    if old == 0 {
        return Check::new(
            State::Good,
            what,
            format!("all {} on this build", servers.len()),
            None,
        );
    }
    Check::new(
        State::Attention,
        what,
        format!(
            "{old} of {} started before this build was installed",
            servers.len()
        ),
        Some(
            "reopen those sessions when convenient; until then their floo_* tools are the old ones",
        ),
    )
}

struct Process {
    age: Duration,
    command: String,
}

impl Process {
    fn is_tool_server(&self) -> bool {
        self.command
            .strip_suffix(" mcp")
            .is_some_and(|c| c == "fl" || c.ends_with("/fl"))
    }
}

fn processes() -> Vec<Process> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-Ao", "etime=,command="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (age, command) = l.trim().split_once(' ')?;
            Some(Process {
                age: elapsed(age)?,
                command: command.trim().to_string(),
            })
        })
        .collect()
}

/// `ps`'s `[[dd-]hh:]mm:ss`.
fn elapsed(s: &str) -> Option<Duration> {
    let (days, clock) = match s.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, s),
    };
    let secs = clock
        .split(':')
        .try_fold(0u64, |acc, part| Some(acc * 60 + part.parse::<u64>().ok()?))?;
    Some(Duration::from_secs(days * 86_400 + secs))
}

fn first_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(age_s: u64, command: &str) -> Process {
        Process {
            age: Duration::from_secs(age_s),
            command: command.into(),
        }
    }

    /// The failure this command exists for: codex skipped the untrusted hooks
    /// without a word, and nothing anywhere said so.
    #[test]
    fn an_open_session_that_never_registered_is_pointed_out() {
        let c = runtime("codex", true, Some((0, 1)));
        assert_eq!(c.state, State::Attention);
        assert!(c.next.unwrap().contains("hooks"));
        assert_eq!(runtime("codex", true, Some((2, 1))).state, State::Attention);
        assert_eq!(runtime("codex", true, Some((2, 0))).state, State::Good);
    }

    /// Good is only ever said of something seen.
    #[test]
    fn without_evidence_the_answer_is_unknown() {
        assert_eq!(runtime("codex", true, Some((0, 0))).state, State::Unknown);
        assert_eq!(runtime("codex", true, None).state, State::Unknown);
        assert_eq!(runtime("codex", false, None).state, State::Absent);
        assert_eq!(old_tools(&[], Some(Duration::ZERO)).state, State::Unknown);
    }

    #[test]
    fn the_service_is_compared_with_this_binary() {
        let (a, b) = ("0.3.8 (aaaaaaa, 2026-01-01)", "0.3.9 (bbbbbbb, 2026-01-02)");
        assert_eq!(service(Some(a), a).state, State::Good);
        assert_eq!(service(Some(a), b).state, State::Attention);
        assert_eq!(service(None, a).state, State::Attention);
    }

    #[test]
    fn only_tool_servers_older_than_the_install_are_counted() {
        let ps = [
            process(500, "fl mcp"),
            process(50, "/Users/someone/.local/bin/fl mcp"),
            process(900, "vim fl mcp notes"),
            process(900, "/opt/other/shuffl mcp"),
        ];
        let c = old_tools(&ps, Some(Duration::from_secs(100)));
        assert_eq!(c.state, State::Attention);
        assert!(c.found.starts_with("1 of 2 "), "{}", c.found);
        assert_eq!(
            old_tools(&ps, Some(Duration::from_secs(600))).state,
            State::Good
        );
    }

    #[test]
    fn elapsed_time_is_read_in_every_form_ps_prints() {
        let s = |t| elapsed(t).map(|d| d.as_secs());
        assert_eq!(s("00:07"), Some(7));
        assert_eq!(s("02:03:04"), Some(7384));
        assert_eq!(s("21-16:00:00"), Some(21 * 86_400 + 57_600));
        assert_eq!(s("ELAPSED"), None);
    }
}
