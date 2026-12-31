//! The security-critical injection path: `wake()` only ever types
//! a fixed control string into another session's pane. Message content stays
//! in the DB; the target reads it via `/fl inbox`. A hostile peer can at most
//! make the target *check its inbox* — never execute arbitrary content.
//!
//! `type_raw()` is the escape hatch for targets with no `/fl inbox`
//! equivalent (another agent CLI that just reads keyboard input). It has none
//! of the above guarantee.

use crate::pane::{submit_blind, submit_checked, Hold, Pane, TerminalPane, TmuxPane};
use crate::resolve::Target;
use crate::terminal;
use anyhow::{bail, Context, Result};
use tp_core::prompt::PromptSpec;

/// The default phrase typed into a peer pane, for a runtime that declares
/// none. The phrase is a property of the runtime, not of floonet (a runtime
/// without this slash command would reject it), so a runtime may declare its
/// own and the caller resolves it: `tp-reach` holds no runtime knowledge.
/// The pane invariant holds either way: the phrase comes from an
/// operator-controlled descriptor, and no part of it derives from the request.
pub const CONTROL_STRING: &str = "/fl inbox";

/// Who is calling `wake()`; decides which backends are even attempted.
/// `Target::Terminal` requires the AppleScript-driving process to hold the
/// Automation TCC grant. A CLI launched inside a terminal inherits it through
/// the responsible-process chain; `fld`, a bare LaunchAgent, has no such chain
/// and must never attempt it, expressed as a precondition rather than a
/// runtime failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// A CLI process invoked directly or as a subprocess of the terminal
    /// (`fl ask`, `fl mcp`). May use any backend, including AppleScript.
    Cli,
    /// `fld`, the background LaunchAgent. TCC-blocked from AppleScript by
    /// construction; restricted to TCC-free backends.
    Daemon,
}

/// What a wake types and how it looks first.
#[derive(Debug, Clone, Copy)]
pub struct WakeText<'a> {
    pub control: &'a str,
    /// How the target's runtime draws its prompt. `None` types without looking.
    pub prompt: Option<&'a PromptSpec>,
    /// Whether text in the prompt may be typed over once, to learn whether it
    /// is only a suggestion. See `pane::submit_checked`.
    pub probe: bool,
}

impl<'a> WakeText<'a> {
    /// Type `control` without reading the screen.
    pub fn blind(control: &'a str) -> Self {
        Self {
            control,
            prompt: None,
            probe: false,
        }
    }
}

/// Type the control string into the target, unless its prompt is in use.
/// `Target::Unreachable` / `Target::NotLive` are no-ops (mailbox-only
/// delivery).
pub fn wake(
    target: &Target,
    session_id: &str,
    text: WakeText<'_>,
    caller: Caller,
) -> Result<Option<Hold>> {
    // A channel has no prompt to look at.
    if let Target::Channel(chan) = target {
        deliver_via_channel(chan, text.control, session_id)?;
        return Ok(None);
    }
    with_pane(target, caller, |pane| match text.prompt {
        Some(spec) => submit_checked(pane, text.control, spec, text.probe),
        None => submit_blind(pane, text.control).map(|()| None),
    })
    .map(Option::flatten)
}

/// Type arbitrary text directly into the target pane. Not the safe path: it
/// exists only for targets with no `/fl inbox` equivalent to dereference
/// through. Whatever is passed lands in the target's input as if typed, with
/// none of `wake()`'s guarantee that only a fixed string crosses the pane
/// boundary, and no confirmation gate on the receiving end.
pub fn type_raw(target: &Target, text: &str, caller: Caller) -> Result<()> {
    // No session id: `type_raw` is the pane-only escape hatch and never targets
    // a channel, whose whole purpose is addressing one session.
    if let Target::Channel(chan) = target {
        return deliver_via_channel(chan, text, "");
    }
    with_pane(target, caller, |pane| submit_blind(pane, text)).map(drop)
}

/// Hand the control string to a runtime-declared channel. Hand-rolled rather
/// than pulling an HTTP client into this crate: the request is one fixed
/// shape to a loopback address, and an HTTP client would drag an async
/// runtime into a synchronous crate. `DeliveryChannel::parse` has already
/// refused anything non-loopback.
fn deliver_via_channel(
    chan: &crate::resolve::DeliveryChannel,
    text: &str,
    session_id: &str,
) -> Result<()> {
    use crate::resolve::DeliveryChannel;
    use std::io::Write;

    match chan {
        DeliveryChannel::Exec(argv) => {
            let mut child = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                // The receiver has to know which session to drain; a
                // multiplexed host serves many at once.
                .arg(session_id)
                .stdin(std::process::Stdio::piped())
                // Under `fl mcp` our stdout is the protocol stream.
                .stdout(std::process::Stdio::null())
                .spawn()
                .with_context(|| format!("spawning delivery channel {:?}", argv[0]))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes())?;
            }
            // Wait: a channel that fails must surface as a failed wake, not as a
            // silently orphaned process reported as success.
            let status = child.wait()?;
            if !status.success() {
                bail!("delivery channel {:?} exited with {status}", argv[0]);
            }
            Ok(())
        }
        DeliveryChannel::Http(url) => {
            let (host, port, path) = split_loopback_url(url)?;
            let body = format!(
                "{{\"session_id\":{},\"control\":{}}}",
                json_string(session_id),
                json_string(text)
            );
            let req = format!(
                "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let addr = format!("{host}:{port}");
            let mut stream = std::net::TcpStream::connect(&addr)
                .with_context(|| format!("connecting to delivery channel {addr}"))?;
            // Bounded: a wedged listener must not hang the daemon's delivery loop.
            stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
            stream.write_all(req.as_bytes())?;
            // Read until the status line is complete, not until one syscall
            // returns: TCP may deliver a partial line. Bounded three ways so a
            // wedged listener cannot hang the delivery loop: the read timeout
            // above, a 64-byte ceiling, and stopping at the first CR or LF.
            use std::io::Read;
            let mut head = Vec::with_capacity(64);
            let mut byte = [0u8; 1];
            while head.len() < 64 {
                match stream.read(&mut byte) {
                    Ok(0) => break, // peer closed; judge what we have
                    Ok(_) => {
                        if byte[0] == b'\r' || byte[0] == b'\n' {
                            break;
                        }
                        head.push(byte[0]);
                    }
                    Err(_) => break, // timeout or reset; same
                }
            }
            let status_line = String::from_utf8_lossy(&head);
            // Treat any 2xx as delivered; the body is not part of the contract.
            if !status_line
                .split(' ')
                .nth(1)
                .is_some_and(|c| c.starts_with('2'))
            {
                bail!("delivery channel {url} answered {:?}", status_line.trim());
            }
            Ok(())
        }
    }
}

/// `http://127.0.0.1:8125/path` → `("127.0.0.1", 8125, "/path")`.
fn split_loopback_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| anyhow::anyhow!("not an http url: {url}"))?;
    let (hostport, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = hostport
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("delivery channel needs an explicit port: {url}"))?;
    Ok((
        host.to_string(),
        port.parse().with_context(|| format!("bad port in {url}"))?,
        format!("/{path}"),
    ))
}

/// JSON string escaping. The control string is descriptor-supplied text, not a
/// constant, so the escaping carries the body's validity: JSON forbids a raw
/// C0 control, and one would make the runtime reject the whole request.
fn json_string(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Runs `f` on the pane behind `target`; `None` when it has none.
fn with_pane<T>(
    target: &Target,
    caller: Caller,
    f: impl FnOnce(&mut dyn Pane) -> Result<T>,
) -> Result<Option<T>> {
    match target {
        Target::Tmux(pane) => f(&mut TmuxPane {
            pane,
            run: &mut |args| {
                std::process::Command::new(crate::pane::tmux())
                    .args(args)
                    .output()
            },
        })
        .map(Some),
        Target::Terminal { id, tty } => {
            if caller == Caller::Daemon {
                // Fail loud: a daemon-side caller reaching this branch is a bug
                // in target resolution or caller wiring, not a degraded outcome.
                bail!("refusing AppleScript injection from the daemon path (TCC-blocked by design — a LaunchAgent holds no Automation grant)");
            }
            let Some(cfg) = terminal::all().into_iter().find(|c| c.id == *id) else {
                // The descriptor was there at resolve time and is not now (a
                // config file edited mid-flight). Say which one, not "the
                // terminal closed".
                bail!("terminal backend {id:?} is no longer configured");
            };
            f(&mut TerminalPane { cfg: &cfg, tty }).map(Some)
        }
        Target::Channel(_) | Target::Unreachable | Target::NotLive => Ok(None),
    }
}

#[cfg(test)]
mod json_tests {
    use super::json_string;

    /// Every C0 control has to leave as an escape: JSON forbids a raw one, and
    /// a descriptor author supplies the control string.
    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(json_string("a\rb"), r#""a\rb""#);
        assert_eq!(json_string("a\tb"), r#""a\tb""#);
        assert_eq!(json_string("a\u{8}b\u{c}"), r#""a\bb\f""#);
        assert_eq!(json_string("a\u{1}b\u{1f}"), r#""a\u0001b\u001f""#);
        assert_eq!(json_string("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }
}

#[cfg(test)]
mod tmux_tests {
    use crate::pane::{submit_blind, TmuxPane};
    use std::os::unix::process::ExitStatusExt as _;
    use std::time::{Duration, Instant};

    type Calls = std::rc::Rc<std::cell::RefCell<Vec<(Vec<String>, Instant)>>>;

    fn tmux_type(
        pane: &str,
        text: &str,
        run: &mut dyn FnMut(&[&str]) -> std::io::Result<std::process::Output>,
    ) -> anyhow::Result<()> {
        submit_blind(
            &mut TmuxPane {
                pane,
                run: &mut |args| run(args),
            },
            text,
        )
    }

    /// Records every invocation and the moment it happened.
    fn recorder(
        fail_first: bool,
    ) -> (
        Calls,
        impl FnMut(&[&str]) -> std::io::Result<std::process::Output>,
    ) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = calls.clone();
        let run = move |args: &[&str]| {
            let n = log.borrow().len();
            log.borrow_mut()
                .push((args.iter().map(|a| a.to_string()).collect(), Instant::now()));
            let code = if fail_first && n == 0 { 1 << 8 } else { 0 };
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(code),
                stdout: Vec::new(),
                stderr: b"can't find pane: %9".to_vec(),
            })
        };
        (calls, run)
    }

    /// Measured on two TUIs in tmux, from an empty prompt each time: text and
    /// Enter in ONE `send-keys` left the text in the prompt unsubmitted in both
    /// Claude Code and codex — the Enter arrives inside the same burst and is
    /// taken as part of a paste. That is a wake that reports success while the
    /// target never reads its inbox.
    #[test]
    fn the_text_and_the_enter_are_separate_sends() {
        let (calls, mut run) = recorder(false);
        tmux_type("%3", "Check your inbox", &mut run).unwrap();
        let calls = calls.borrow();
        let sent: Vec<(&str, &str)> = calls
            .iter()
            .map(|(a, _)| (a[4].as_str(), a.last().unwrap().as_str()))
            .collect();
        assert_eq!(sent, [("Check your inbox", "%3"), ("\r", "%3")]);
    }

    /// The real thing, in a pane the user has scrolled back: keys would go to
    /// tmux's copy mode. The program gets the bytes and the view stays put.
    #[test]
    fn a_scrolled_back_pane_gets_the_wake_and_keeps_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let got = dir.path().join("got");
        let socket = format!("floonet-test-{}", std::process::id());
        let tmux = |args: &[&str]| {
            std::process::Command::new(crate::pane::tmux())
                .args(["-L", &socket, "-f", "/dev/null"])
                .args(args)
                .output()
        };
        let program = format!("stty raw -echo; echo ready; cat -u > '{}'", got.display());
        if !tmux(&["new-session", "-d", "sh", "-c", &program]).is_ok_and(|o| o.status.success()) {
            return; // no tmux on this machine
        }
        let text = |args: &[&str]| {
            let out = tmux(args).unwrap().stdout;
            String::from_utf8_lossy(&out).trim().to_string()
        };
        let until = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until(&|| text(&["capture-pane", "-p"]).contains("ready"));
        let pane = text(&["display-message", "-p", "#{pane_id}"]);
        tmux(&["copy-mode"]).unwrap();

        let sent = tmux_type(&pane, "Check your floonet inbox;", &mut |args| tmux(args));
        until(&|| std::fs::read(&got).is_ok_and(|b| b.ends_with(b"\r")));
        let mode = text(&["display-message", "-p", "#{pane_in_mode}"]);
        tmux(&["kill-server"]).unwrap();

        sent.unwrap();
        assert_eq!(
            std::fs::read_to_string(&got).unwrap(),
            "Check your floonet inbox;\r"
        );
        assert_eq!(mode, "1");
    }

    /// Separate sends were not enough for codex: with no pause between them it
    /// still swallowed the Enter. 200ms submitted in both TUIs on the slowest
    /// machine tested.
    #[test]
    fn the_enter_waits_for_the_text_to_settle() {
        let (calls, mut run) = recorder(false);
        tmux_type("%3", "x", &mut run).unwrap();
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2, "{calls:?}");
        let gap = calls[1].1.duration_since(calls[0].1);
        assert!(
            gap >= Duration::from_millis(200),
            "Enter followed the text after {gap:?}; codex takes that as part of the paste"
        );
    }

    /// Enter into a pane whose text never arrived would submit whatever the
    /// user had half-typed there.
    #[test]
    fn a_failed_text_send_sends_no_enter_and_names_the_pane() {
        let (calls, mut run) = recorder(true);
        let err = tmux_type("%9", "x", &mut run).unwrap_err().to_string();
        assert!(
            !calls
                .borrow()
                .iter()
                .any(|(a, _)| a.iter().any(|x| x == "\r")),
            "no Enter after a failed send"
        );
        assert!(
            err.contains("tmux paste-buffer failed") && err.contains("%9"),
            "{err}"
        );
    }
}
