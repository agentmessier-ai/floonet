//! Wakes `fld` could not do itself, held for the panel to do.
//!
//! `fld` is a LaunchAgent and holds no Automation grant, so it cannot type
//! into an iTerm2 session; a message that arrives over HTTP for one is stored
//! and nothing wakes it. The panel is a GUI app the operator granted iTerm2
//! automation to, and it already polls `fld` every two seconds. So the HTTP
//! path leaves the session id here, the panel takes the list on its next poll
//! and runs `fl wake` for each, which types only the runtime's fixed control
//! string through the ordinary CLI wake (same coalescing, same attempt cap).
//!
//! A wake whose target had a draft or an open menu in its prompt is held here
//! too (`hold`) and handed out again a little later, until the session has
//! been woken or has read its messages by itself.
//!
//! In memory on purpose: a restart loses what is held, and those messages are
//! still in their mailboxes, exactly as they were before this existed.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How recently the panel must have asked for the list to count as running.
/// It polls every 2 s; this leaves room for a slow cycle.
const PANEL_FRESH: Duration = Duration::from_secs(10);

/// How long to wait before looking at a prompt that was in use again. The wait
/// grows with how long it has been held, so a draft left overnight is not
/// looked at every ten seconds.
const RETRY_MIN: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// How long the same text must have sat in a prompt before a wake may type
/// over it to learn whether it is a suggestion the runtime drew. Long enough
/// that nobody is typing it.
const PROBE_AFTER: Duration = Duration::from_secs(15);

/// A hold not renewed for this long is over: the wake went through.
const HOLD_STALE: Duration = Duration::from_secs(180);

struct Pending {
    due: Instant,
    /// `fld` can do this one itself, if no panel does.
    daemon_can: bool,
}

struct Held {
    /// What was in the way, as an opaque key; empty for a menu.
    key: String,
    since: Instant,
    renewed: Instant,
    probed: bool,
}

struct Relay {
    pending: BTreeMap<String, Pending>,
    held: BTreeMap<String, Held>,
    panel_seen: Option<Instant>,
}

impl Relay {
    const fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
            held: BTreeMap::new(),
            panel_seen: None,
        }
    }

    fn panel_is_polling(&self, now: Instant) -> bool {
        self.panel_seen
            .is_some_and(|t| now.duration_since(t) < PANEL_FRESH)
    }

    fn hold(&mut self, session: &str, key: &str, daemon_can: bool, now: Instant) -> HoldReply {
        self.held
            .retain(|_, h| now.duration_since(h.renewed) < HOLD_STALE);
        let h = self
            .held
            .entry(session.to_string())
            .and_modify(|h| h.renewed = now)
            .or_insert_with(|| Held::new(key, now));
        if h.key != key {
            *h = Held::new(key, now);
        }
        let age = now.duration_since(h.since);
        let probe = !key.is_empty() && !h.probed && age >= PROBE_AFTER;
        h.probed |= probe;
        self.pending.insert(
            session.to_string(),
            Pending {
                due: now + (age / 4).clamp(RETRY_MIN, RETRY_MAX),
                daemon_can,
            },
        );
        HoldReply {
            retried: daemon_can || self.panel_is_polling(now),
            probe,
        }
    }

    fn due(&mut self, now: Instant, wanted: impl Fn(&Pending) -> bool) -> Vec<String> {
        let ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.due <= now && wanted(p))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.pending.remove(id);
        }
        ids
    }
}

impl Held {
    fn new(key: &str, now: Instant) -> Self {
        Self {
            key: key.to_string(),
            since: now,
            renewed: now,
            probed: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldReply {
    /// Whether anything will try again.
    pub retried: bool,
    /// Try once more now, typing over the text to see whether it is real.
    pub probe: bool,
}

static RELAY: Mutex<Relay> = Mutex::new(Relay::new());

fn relay() -> std::sync::MutexGuard<'static, Relay> {
    RELAY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hold `session_id` for the panel to wake. Returns whether a panel is
/// polling, so the caller does not report a wake that nothing will do.
pub fn defer(session_id: &str) -> bool {
    let mut r = relay();
    let now = Instant::now();
    r.pending.insert(
        session_id.to_string(),
        Pending {
            due: now,
            daemon_can: false,
        },
    );
    r.panel_is_polling(now)
}

/// Hold a wake whose target's prompt is in use, to be tried again. `key`
/// stands for the text in the way (never the text itself) and is empty for a
/// menu; `daemon_can` says whether `fld` can reach that pane without the panel.
pub fn hold(session_id: &str, key: &str, daemon_can: bool) -> HoldReply {
    relay().hold(session_id, key, daemon_can, Instant::now())
}

/// Every wake that is due, handed over. Called by the panel's poll, which is
/// also how a running panel is known to be running.
pub fn take() -> Vec<String> {
    let mut r = relay();
    let now = Instant::now();
    r.panel_seen = Some(now);
    r.due(now, |_| true)
}

/// The due wakes `fld` can do itself, when no panel is there to take them.
pub fn take_without_panel() -> Vec<String> {
    let mut r = relay();
    let now = Instant::now();
    if r.panel_is_polling(now) {
        return Vec::new();
    }
    r.due(now, |p| p.daemon_can)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, because the state is process-wide.
    #[test]
    fn held_wakes_are_handed_over_once_and_a_polling_panel_is_known() {
        let _ = take();
        assert!(defer("m/claude_code/a"), "the panel polled just now");
        defer("m/claude_code/a");
        defer("m/claude_code/b");
        assert_eq!(take(), vec!["m/claude_code/a", "m/claude_code/b"]);
        assert!(take().is_empty(), "handed over once");

        relay().panel_seen = None;
        assert!(!defer("m/claude_code/c"), "no panel has polled");
        let _ = take();
    }

    #[test]
    fn a_held_wake_comes_back_later_and_less_often() {
        let mut r = Relay::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        r.hold("a", "", true, t0);
        assert!(r.due(at(9), |_| true).is_empty());
        assert_eq!(r.due(at(10), |_| true), ["a"]);
        assert!(r.due(at(11), |_| true).is_empty(), "handed over once");

        for s in [60, 120, 180, 240] {
            r.hold("a", "", true, at(s));
        }
        assert!(
            r.due(at(299), |_| true).is_empty(),
            "held 4 min: once a minute"
        );
        assert_eq!(r.due(at(300), |_| true), ["a"]);
    }

    #[test]
    fn the_same_text_is_probed_once_and_a_menu_never() {
        let mut r = Relay::new();
        let t0 = Instant::now();
        let mut probe =
            |key: &str, s: u64| r.hold("a", key, true, t0 + Duration::from_secs(s)).probe;
        assert!(!probe("k1", 0));
        assert!(!probe("k1", 10), "someone may still be typing it");
        assert!(probe("k1", 20));
        assert!(!probe("k1", 60), "once");
        assert!(!probe("k2", 70), "new text starts over");
        assert!(probe("k2", 90));
        assert!(!probe("", 100));
        assert!(!probe("", 200));
    }

    #[test]
    fn a_hold_nothing_can_retry_says_so() {
        let mut r = Relay::new();
        let now = Instant::now();
        assert!(!r.hold("a", "", false, now).retried);
        assert!(r.hold("a", "", true, now).retried);
        r.panel_seen = Some(now);
        assert!(r.hold("a", "", false, now).retried);
    }
}
