//! What an agent's input prompt holds, read off its screen.
//!
//! A wake types a line into someone's terminal and presses Enter. When the
//! prompt already holds the user's half-typed message, Enter sends it; when a
//! question or a permission menu is open, Enter answers it. Both happened
//! (measured over one machine's transcripts: 8 of 218 questions were answered
//! by a wake, and 44 of 3204 wakes sent a draft), so the screen is read first.
//!
//! What a prompt looks like is the runtime's vocabulary, so each descriptor
//! declares it (`[capabilities.prompt]`) and this module only applies it.

use serde::Deserialize;

/// How a runtime draws its input prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSpec {
    /// What the prompt's first line starts with. Empty when it draws none.
    #[serde(default)]
    pub caret: String,
    /// The prompt sits between two horizontal rules.
    #[serde(default)]
    pub framed: bool,
    /// Openings of the grey text shown in an empty prompt.
    #[serde(default)]
    pub placeholders: Vec<String>,
    /// Key hints, lowercase, that the runtime prints under a menu.
    #[serde(default)]
    pub menu_hints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptState {
    Empty,
    /// The text in the prompt.
    Draft(String),
    /// A question, a permission request or another menu that Enter answers.
    Menu,
    /// Not a screen this spec describes.
    Unknown,
}

/// How far up from the bottom to look. A terminal may answer with scrollback,
/// where an earlier prompt can still be drawn.
const TAIL_LINES: usize = 60;
/// A menu's key hints are its last line, or wrap onto a few.
const HINT_LINES: usize = 3;
/// How far under an unframed prompt its status lines go.
const STATUS_LINES: usize = 6;

impl PromptSpec {
    pub fn read(&self, screen: &str) -> PromptState {
        let all: Vec<&str> = screen.trim_end().lines().collect();
        let lines = &all[all.len().saturating_sub(TAIL_LINES)..];

        // Before looking for a prompt: a stale one can still be drawn above.
        let hinted = lines
            .iter()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(HINT_LINES)
            .any(|l| {
                let l = l.to_lowercase();
                self.menu_hints.iter().any(|h| l.contains(h.as_str()))
            });
        if hinted {
            return PromptState::Menu;
        }

        let found = if self.framed {
            self.framed_text(lines)
        } else {
            self.unframed_text(lines)
        };
        let Some(text) = found else {
            // A selected row with no prompt around it: a menu whose hints are
            // cut off by a narrow window.
            let selected = !self.caret.is_empty()
                && self.framed
                && lines
                    .iter()
                    .rev()
                    .take(12)
                    .any(|l| l.trim_start().starts_with(&self.caret));
            return if selected {
                PromptState::Menu
            } else {
                PromptState::Unknown
            };
        };
        if text.is_empty() || self.placeholders.iter().any(|p| text.starts_with(p)) {
            PromptState::Empty
        } else {
            PromptState::Draft(text)
        }
    }

    /// The text between the lowest two rules that hold a prompt.
    fn framed_text(&self, lines: &[&str]) -> Option<String> {
        let rules: Vec<usize> = (0..lines.len()).filter(|i| is_rule(lines[*i])).collect();
        rules.windows(2).rev().find_map(|w| {
            let inside = &lines[w[0] + 1..w[1]];
            let first = inside.first().map_or("", |l| l.trim_start());
            first
                .strip_prefix(self.caret.as_str())
                .map(|rest| joined(rest, inside.get(1..).unwrap_or_default()))
        })
    }

    /// The text from the lowest caret line to the next blank line or rule.
    fn unframed_text(&self, lines: &[&str]) -> Option<String> {
        if self.caret.is_empty() {
            return None;
        }
        let at = lines.iter().rposition(|l| l.starts_with(&self.caret))?;
        let end = lines[at..]
            .iter()
            .position(|l| l.trim().is_empty() || is_rule(l))
            .map_or(lines.len(), |n| at + n);
        let below = lines[end..].iter().filter(|l| !l.trim().is_empty()).count();
        (below <= STATUS_LINES).then(|| joined(&lines[at][self.caret.len()..], &lines[at + 1..end]))
    }
}

fn joined(first: &str, rest: &[&str]) -> String {
    std::iter::once(first)
        .chain(rest.iter().copied())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn is_rule(line: &str) -> bool {
    line.trim_start()
        .chars()
        .take_while(|c| *c == '\u{2500}')
        .count()
        >= 8
}

/// Whether two prompt texts are the same but for where the lines wrapped.
pub fn same_text(a: &str, b: &str) -> bool {
    let bare = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    bare(a) == bare(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude() -> PromptSpec {
        PromptSpec {
            caret: "\u{276f}".into(),
            framed: true,
            placeholders: vec!["Try \"".into()],
            menu_hints: vec!["esc to cancel".into(), "enter to select".into()],
        }
    }

    fn codex() -> PromptSpec {
        PromptSpec {
            caret: "\u{203a}".into(),
            framed: false,
            placeholders: vec!["Ask Codex".into()],
            menu_hints: vec!["enter continue".into()],
        }
    }

    const RULE: &str = "────────────────────────────────────────";

    fn boxed(inside: &str) -> String {
        format!("some reply\n\n{RULE}\n{inside}\n{RULE}\n  auto mode on · esc to interrupt\n\n\n")
    }

    #[test]
    fn an_empty_prompt_is_empty_whether_or_not_the_agent_is_working() {
        assert_eq!(claude().read(&boxed("❯\u{a0}")), PromptState::Empty);
        assert_eq!(
            claude().read(&boxed("❯ Try \"fix lint errors\"")),
            PromptState::Empty
        );
    }

    #[test]
    fn a_draft_is_read_whole_across_wrapped_lines() {
        assert_eq!(
            claude().read(&boxed("❯ half typed\n  second line")),
            PromptState::Draft("half typed\nsecond line".into())
        );
        assert!(same_text(
            "half typed\nsecond line",
            "half typedsecond line"
        ));
    }

    /// Screens captured from Claude Code 2.1.358.
    #[test]
    fn a_question_and_a_permission_request_are_menus() {
        let question = format!(
            "❯ earlier message\n\n{RULE}\n  Ask · Drink\n\n  Tea or coffee?\n\n  ❯ 1. Tea\n    \
             2. Coffee\n\n  ↑/↓ to navigate · enter to select · esc to cancel\n"
        );
        let permission = format!(
            "{RULE}\n Bash command\n Do you want to proceed?\n ❯ No\n   Yes\n\n tab to amend · esc to cancel\n"
        );
        for screen in [question.clone(), permission] {
            assert_eq!(claude().read(&screen), PromptState::Menu, "{screen}");
        }
        // A prompt drawn earlier and still in the scrollback does not hide it.
        assert_eq!(claude().read(&(boxed("❯") + &question)), PromptState::Menu);
        // Nor does a window too narrow for the hints.
        let cut = question.replace("enter to select · esc to cancel", "ent…");
        assert_eq!(claude().read(&cut), PromptState::Menu);
    }

    #[test]
    fn an_unframed_prompt_ends_at_the_blank_line_under_it() {
        let screen =
            |p: &str| format!("› earlier message\n\nreply\n\n› {p}\n\n  GPT low · ~/dev\n");
        assert_eq!(
            codex().read(&screen("Ask Codex to do anything")),
            PromptState::Empty
        );
        assert_eq!(
            codex().read(&screen("half typed")),
            PromptState::Draft("half typed".into())
        );
        assert_eq!(
            codex().read("  Trust this folder?\n› 1. Trust and continue\n  2. Back\n\n  enter continue · esc back\n"),
            PromptState::Menu
        );
    }

    /// Codex 6.3 in tmux: a rule right under the prompt, no blank line. Read as
    /// part of the prompt, it made every wake look like someone else's draft.
    #[test]
    fn an_unframed_prompt_also_ends_at_a_rule() {
        let screen = |p: &str| {
            format!("reply\n{RULE}\n› {p}\n{RULE}\n  GPT low · ~/dev\n  ? for shortcuts\n")
        };
        assert_eq!(
            codex().read(&screen("Check your inbox\n  and reply")),
            PromptState::Draft("Check your inbox\nand reply".into())
        );
        assert_eq!(
            codex().read(&screen("Ask Codex to do anything")),
            PromptState::Empty
        );
    }

    #[test]
    fn a_frame_without_a_caret_is_read_the_same_way() {
        let pi = PromptSpec {
            framed: true,
            ..Default::default()
        };
        assert_eq!(
            pi.read(&format!("{RULE}\n\n{RULE}\n~/dev\n")),
            PromptState::Empty
        );
        assert_eq!(
            pi.read(&format!("{RULE}\nhalf\n{RULE}\n~/dev\n")),
            PromptState::Draft("half".into())
        );
    }

    #[test]
    fn any_other_screen_is_unknown() {
        assert_eq!(claude().read("$ ls\nfile\n$ "), PromptState::Unknown);
        assert_eq!(codex().read(""), PromptState::Unknown);
    }
}
