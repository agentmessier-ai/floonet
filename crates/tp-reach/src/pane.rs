//! One pane, driven a keystroke at a time, and the wake that looks before it
//! presses Enter.
//!
//! Enter means "send this" in a prompt and "yes, that one" in a menu, so a
//! wake types only into an empty prompt, and submits only once the prompt
//! holds the control string and nothing else.

use crate::terminal::TerminalConfig;
use anyhow::{bail, Result};
use std::time::{Duration, Instant};
use tp_core::prompt::{same_text, PromptSpec, PromptState};

/// How long typed text is left to settle before Enter is sent. See
/// [`submit_blind`] for the measurement behind the number.
const TMUX_SETTLE: Duration = Duration::from_millis(200);

/// Claude Code treats a large chunk of characters arriving at once as a paste,
/// whose trailing newline is inserted rather than submitted, so Enter must
/// arrive as its own chunk. Far beyond any input-coalescing window and
/// invisible next to the two `osascript` spawns around it.
const TERMINAL_SETTLE: Duration = Duration::from_millis(400);

/// How long to wait for the prompt to show what was typed, or to let go of it.
const REDRAW: Duration = Duration::from_millis(2_000);
const POLL: Duration = Duration::from_millis(100);

/// Why a wake typed nothing, or left nothing behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// The prompt holds text that is not ours: the user is mid-sentence, or
    /// the runtime is showing a suggestion that reads the same on a screen.
    Draft(String),
    /// A question or a permission request is open.
    Menu,
}

pub(crate) trait Pane {
    fn settle(&self) -> Duration;
    /// The screen, or `None` where this backend cannot answer.
    fn screen(&mut self) -> Result<Option<String>>;
    fn type_text(&mut self, text: &str) -> Result<()>;
    fn enter(&mut self) -> Result<()>;
    fn erase(&mut self, chars: usize) -> Result<()>;
}

/// Types `text` and presses Enter without looking.
///
/// Two sends with a pause between, not one. Measured from an empty prompt:
/// text and Enter in a single `send-keys` left the text unsubmitted in both
/// Claude Code and codex, because the Enter lands inside the same burst and
/// the TUI takes it as part of a paste. Codex swallowed it even from a
/// separate send with no pause; 200ms submitted in both. The failure is
/// silent on this side, so a wake reported success while the target never read
/// its inbox.
pub(crate) fn submit_blind(pane: &mut dyn Pane, text: &str) -> Result<()> {
    pane.type_text(text)?;
    std::thread::sleep(pane.settle());
    pane.enter()
}

/// Types `text` into an empty prompt and submits it, or says what is in the
/// way. `probe` allows typing over text that may be only a suggestion: a
/// suggestion vanishes when something is typed, a draft does not, and in that
/// case what was typed is erased again.
///
/// A screen the spec does not recognise is submitted blind. That is what a
/// wake always did, and the alternative is a session that becomes unreachable
/// the day its runtime redraws its prompt.
pub(crate) fn submit_checked(
    pane: &mut dyn Pane,
    text: &str,
    spec: &PromptSpec,
    probe: bool,
) -> Result<Option<Hold>> {
    let before = pane.screen()?.unwrap_or_default();
    let ours = |d: &str| is_ours(d, text, &before);
    match spec.read(&before) {
        PromptState::Unknown => {
            submit_blind(pane, text)?;
            return Ok(None);
        }
        PromptState::Menu => return Ok(Some(Hold::Menu)),
        // Typed by an earlier wake that could not submit it.
        PromptState::Draft(d) if same_text(&d, text) => {}
        PromptState::Draft(d) if !probe => return Ok(Some(Hold::Draft(d))),
        PromptState::Draft(_) | PromptState::Empty => {
            pane.type_text(text)?;
            std::thread::sleep(pane.settle());
        }
    }

    let typed = wait_until(pane, spec, |s| match s {
        PromptState::Menu => true,
        // Shorter: still being drawn. Same or longer: all of it is there.
        PromptState::Draft(d) => bare_len(d) >= bare_len(text),
        PromptState::Empty | PromptState::Unknown => false,
    })?;
    match typed {
        PromptState::Draft(d) if ours(&d) => {}
        // Opened while we typed. Our text waits in the prompt behind it, and
        // the next attempt finds it there and only presses Enter.
        PromptState::Menu => return Ok(Some(Hold::Menu)),
        PromptState::Draft(d) => {
            // Someone else's text is in there too. Ours went in at the cursor,
            // so that is where backspace takes it from.
            if bare(&d).contains(&bare(text)) {
                pane.erase(text.chars().count())?;
            }
            return Ok(Some(Hold::Draft(d)));
        }
        // Never drawn: a terminal whose send submits on its own (Terminal.app),
        // or a screen that stopped being readable. Enter on an empty prompt
        // does nothing.
        PromptState::Empty | PromptState::Unknown => {}
    }

    for _ in 0..2 {
        pane.enter()?;
        let after = wait_until(
            pane,
            spec,
            |s| !matches!(s, PromptState::Draft(d) if ours(d)),
        )?;
        if !matches!(&after, PromptState::Draft(d) if ours(d)) {
            return Ok(None);
        }
    }
    Ok(Some(Hold::Draft(text.to_string())))
}

/// Whether the prompt holds `text` alone. A runtime may draw something under
/// its prompt that the spec takes for input; what follows `text` and was on
/// the screen `before` typing is that, not something a person typed since. A
/// few characters could be on the screen by chance, so they never count.
fn is_ours(draft: &str, text: &str, before: &str) -> bool {
    const CHANCE: usize = 8;
    bare(draft).strip_prefix(&bare(text)).is_some_and(|rest| {
        rest.is_empty() || (rest.chars().count() >= CHANCE && bare(before).contains(rest))
    })
}

fn bare(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn bare_len(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

fn look(pane: &mut dyn Pane, spec: &PromptSpec) -> Result<PromptState> {
    Ok(pane
        .screen()?
        .map_or(PromptState::Unknown, |s| spec.read(&s)))
}

/// The first state `done` accepts, or the last one seen when time runs out.
fn wait_until(
    pane: &mut dyn Pane,
    spec: &PromptSpec,
    done: impl Fn(&PromptState) -> bool,
) -> Result<PromptState> {
    let deadline = Instant::now() + REDRAW;
    loop {
        let state = look(pane, spec)?;
        if done(&state) || Instant::now() >= deadline {
            return Ok(state);
        }
        std::thread::sleep(POLL);
    }
}

pub(crate) type TmuxRun<'a> = dyn FnMut(&[&str]) -> std::io::Result<std::process::Output> + 'a;

/// A tmux pane. `run` executes one tmux invocation: a parameter so a test can
/// record the calls, or point them at a server of its own.
pub(crate) struct TmuxPane<'a> {
    pub pane: &'a str,
    pub run: &'a mut TmuxRun<'a>,
}

impl TmuxPane<'_> {
    fn call(&mut self, verb: &str, args: &[&str]) -> Result<String> {
        let mut argv = vec![verb, "-t", self.pane];
        argv.extend_from_slice(args);
        // `?` alone only propagates a spawn failure. A non-zero exit (the pane
        // closed since resolve, tmux gone) must be a failed wake, or a wake
        // into nothing burns a delivery attempt against MAX_DELIVER — and an
        // Enter after a failed text send would submit whatever was half-typed.
        let out = (self.run)(&argv)?;
        if !out.status.success() {
            bail!(
                "tmux {verb} failed for pane {} (closed since resolve?): {}",
                self.pane,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Pane for TmuxPane<'_> {
    fn settle(&self) -> Duration {
        TMUX_SETTLE
    }
    fn screen(&mut self) -> Result<Option<String>> {
        self.call("capture-pane", &["-p"]).map(Some)
    }
    /// `-l` so the text is typed literally: without it tmux reads an argument
    /// that happens to be a key name ("Enter", "C-c") as that key.
    fn type_text(&mut self, text: &str) -> Result<()> {
        self.call("send-keys", &["-l", text]).map(drop)
    }
    fn enter(&mut self) -> Result<()> {
        self.call("send-keys", &["Enter"]).map(drop)
    }
    fn erase(&mut self, chars: usize) -> Result<()> {
        self.call("send-keys", &["-N", &chars.to_string(), "BSpace"])
            .map(drop)
    }
}

/// A pane of a scriptable terminal, found by its tty. The scripts are
/// generated from that terminal's descriptor, so the quoting hazards live in
/// `terminal` with tests.
pub(crate) struct TerminalPane<'a> {
    pub cfg: &'a TerminalConfig,
    pub tty: &'a str,
}

impl TerminalPane<'_> {
    fn run(&self, script: Option<String>) -> Result<String> {
        let id = &self.cfg.id;
        let Some(script) = script else {
            bail!("terminal backend {id:?} cannot inject (not an applescript backend)");
        };
        let out = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()?;
        if !out.status.success() {
            bail!("osascript failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let Some(rest) = stdout.strip_prefix("ok") else {
            bail!(
                "no {id} window found with tty {} (closed since resolve?)",
                self.tty
            );
        };
        Ok(rest.to_string())
    }
}

impl Pane for TerminalPane<'_> {
    fn settle(&self) -> Duration {
        TERMINAL_SETTLE
    }
    fn screen(&mut self) -> Result<Option<String>> {
        match self.cfg.applescript_read(self.tty) {
            Some(script) => self.run(Some(script)).map(Some),
            None => Ok(None),
        }
    }
    fn type_text(&mut self, text: &str) -> Result<()> {
        self.run(self.cfg.applescript_send(self.tty, text))
            .map(drop)
    }
    fn enter(&mut self) -> Result<()> {
        self.run(self.cfg.applescript_submit(self.tty)).map(drop)
    }
    fn erase(&mut self, chars: usize) -> Result<()> {
        // DEL is what a terminal sends for the Backspace key.
        self.type_text(&"\u{7f}".repeat(chars))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROL: &str = "Check your inbox";

    fn spec() -> PromptSpec {
        PromptSpec {
            caret: ">".into(),
            framed: true,
            menu_hints: vec!["esc to cancel".into()],
            ..Default::default()
        }
    }

    /// A prompt that behaves like the runtimes': text goes in at the end, Enter
    /// takes it away, a suggestion vanishes when something is typed.
    #[derive(Default)]
    struct Fake {
        prompt: String,
        suggestion: String,
        menu: bool,
        menu_after_typing: bool,
        unreadable: bool,
        lost_enters: usize,
        sent: Vec<String>,
        answered: usize,
        typed: usize,
        /// Drawn right under the prompt, where the spec takes it for input.
        chrome: &'static str,
    }

    impl Pane for Fake {
        fn settle(&self) -> Duration {
            Duration::ZERO
        }
        fn screen(&mut self) -> Result<Option<String>> {
            if self.unreadable {
                return Ok(Some("$ ".into()));
            }
            if self.menu {
                return Ok(Some("> 1. Yes\n  2. No\n\nesc to cancel".into()));
            }
            let shown = if self.prompt.is_empty() {
                &self.suggestion
            } else {
                &self.prompt
            };
            let rule = "\u{2500}".repeat(20);
            Ok(Some(format!(
                "{rule}\n> {shown}\n{}\n{rule}\nstatus",
                self.chrome
            )))
        }
        fn type_text(&mut self, text: &str) -> Result<()> {
            self.typed += 1;
            self.prompt.push_str(text);
            self.menu |= self.menu_after_typing;
            Ok(())
        }
        fn enter(&mut self) -> Result<()> {
            if self.menu {
                self.answered += 1;
            } else if self.lost_enters > 0 {
                self.lost_enters -= 1;
            } else {
                self.sent.push(std::mem::take(&mut self.prompt));
            }
            Ok(())
        }
        fn erase(&mut self, chars: usize) -> Result<()> {
            for _ in 0..chars {
                self.prompt.pop();
            }
            Ok(())
        }
    }

    fn wake(pane: &mut Fake, probe: bool) -> Option<Hold> {
        submit_checked(pane, CONTROL, &spec(), probe).unwrap()
    }

    #[test]
    fn an_empty_prompt_is_typed_into_and_submitted_once() {
        let mut p = Fake::default();
        assert_eq!(wake(&mut p, false), None);
        assert_eq!(p.sent, [CONTROL]);
    }

    #[test]
    fn a_draft_is_neither_sent_nor_touched() {
        let mut p = Fake {
            prompt: "half a thought".into(),
            ..Default::default()
        };
        assert_eq!(
            wake(&mut p, false),
            Some(Hold::Draft("half a thought".into()))
        );
        assert_eq!((p.typed, p.sent.len()), (0, 0));
    }

    #[test]
    fn a_menu_is_not_answered() {
        let mut p = Fake {
            menu: true,
            ..Default::default()
        };
        assert_eq!(
            wake(&mut p, true),
            Some(Hold::Menu),
            "not by a probe either"
        );
        assert_eq!((p.typed, p.answered), (0, 0));
    }

    /// The permission request that opens between the look and the Enter. The
    /// text stays behind it, and the next attempt submits it without typing a
    /// second copy.
    #[test]
    fn a_menu_that_opens_mid_wake_is_not_answered_and_the_wake_resumes() {
        let mut p = Fake {
            menu_after_typing: true,
            ..Default::default()
        };
        assert_eq!(wake(&mut p, false), Some(Hold::Menu));
        assert_eq!(p.answered, 0);

        p.menu = false;
        assert_eq!(wake(&mut p, false), None);
        assert_eq!((p.typed, p.sent), (1, vec![CONTROL.to_string()]));
    }

    #[test]
    fn a_lost_enter_is_pressed_again() {
        let mut p = Fake {
            lost_enters: 1,
            ..Default::default()
        };
        assert_eq!(wake(&mut p, false), None);
        assert_eq!(p.sent, [CONTROL]);

        let mut stuck = Fake {
            lost_enters: 9,
            ..Default::default()
        };
        assert_eq!(
            wake(&mut stuck, false),
            Some(Hold::Draft(CONTROL.into())),
            "never reported as a wake"
        );
    }

    #[test]
    fn a_probe_tells_a_suggestion_from_a_draft() {
        let mut ghost = Fake {
            suggestion: "run the tests".into(),
            ..Default::default()
        };
        assert_eq!(
            wake(&mut ghost, false),
            Some(Hold::Draft("run the tests".into()))
        );
        assert_eq!(wake(&mut ghost, true), None);
        assert_eq!(ghost.sent, [CONTROL]);

        let mut draft = Fake {
            prompt: "half a thought".into(),
            ..Default::default()
        };
        assert!(matches!(wake(&mut draft, true), Some(Hold::Draft(_))));
        assert_eq!(draft.prompt, "half a thought", "put back as it was");
        assert!(draft.sent.is_empty());
    }

    /// A runtime that redraws its prompt must not become unreachable: what was
    /// on the screen before typing is not something a person just typed.
    #[test]
    fn a_status_line_read_as_input_does_not_stop_the_wake() {
        let mut p = Fake {
            chrome: "model low, ~/dev, ? for shortcuts",
            suggestion: "Ask anything".into(),
            ..Default::default()
        };
        let spec = PromptSpec {
            placeholders: vec!["Ask anything".into()],
            ..spec()
        };
        assert_eq!(submit_checked(&mut p, CONTROL, &spec, false).unwrap(), None);
        assert_eq!(p.sent, [CONTROL]);
    }

    #[test]
    fn an_unrecognised_screen_is_still_woken() {
        let mut p = Fake {
            unreadable: true,
            ..Default::default()
        };
        assert_eq!(wake(&mut p, false), None);
        assert_eq!(p.sent, [CONTROL]);
    }
}
