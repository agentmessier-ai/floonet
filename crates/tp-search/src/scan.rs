//! On-demand scan provider, the shipping default. Three filter layers:
//!   1. mtime window prunes the file set before anything is opened
//!   2. raw-substring test on the un-parsed line (no JSON parse), with the
//!      part of the query that JSON cannot have written another way
//!   3. `Adapter::parse_line` only on lines that survived (2)
//!
//! Layer 2 is what avoids a full JSON parse of the corpus. A regex query has
//! no cheap prefilter, so it parses every line in the window, bounded by
//! layer 1 and reported via `Coverage`.

use anyhow::Result;
use regex::Regex;
use std::path::PathBuf;
use tp_core::retrieval::{
    Capabilities, Coverage, Query, RawHit, RetrievalProvider, Retrieved, Scope, SessionRow,
    TurnCursor, TurnRef,
};
use tp_core::turn::NormalizedTurn;
use tp_core::SessionId;
use tp_ingest::adapter::{Adapter, SourceFile};

const EXCERPT_RADIUS: usize = 60;

pub struct ScanProvider {
    machine_id: String,
    adapters: Vec<Box<dyn Adapter>>,
    roots: Vec<(String, PathBuf)>,
}

impl ScanProvider {
    pub fn new(
        machine_id: impl Into<String>,
        adapters: Vec<Box<dyn Adapter>>,
        roots: Vec<(String, PathBuf)>,
    ) -> Self {
        Self {
            machine_id: machine_id.into(),
            adapters,
            roots,
        }
    }

    /// The newest `limit` turns of one transcript, parsed from the end: the
    /// window starts at the last few megabytes and doubles until it holds more
    /// turns than asked for, or reaches the start of the file.
    ///
    /// Compaction is still answered correctly for what comes back: a boundary
    /// supersedes only turns before it, so one before the window cannot change
    /// the surface of any turn inside it.
    ///
    /// `before` moves the end from the end of the file to that offset. A
    /// compressed file has no offsets to seek to and is parsed whole.
    #[allow(clippy::too_many_arguments)]
    fn tail(
        &self,
        adapter: &dyn Adapter,
        src: &SourceFile,
        before: Option<u64>,
        include_thinking: bool,
        full: bool,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Retrieved<NormalizedTurn>> {
        let want = limit.max(1);
        let mut window: u64 = 4 << 20;
        let end = before.unwrap_or(u64::MAX);
        let (mut chunk, from) = loop {
            let start = if tp_ingest::source::is_compressed(&src.path) {
                0
            } else {
                line_start_at_or_after(&src.path, src.size.min(end).saturating_sub(window))?
            };
            let chunk = adapter.parse_from(&src.path, start)?;
            let held = chunk.turn_ends.iter().filter(|e| **e <= end).count();
            if held > want || start == 0 {
                break (chunk, start);
            }
            window = window.saturating_mul(2);
        };
        for t in &mut chunk.turns {
            if !include_thinking {
                t.thinking.clear();
                t.blocks
                    .retain(|b| !matches!(b, tp_core::turn::Block::Thinking(_)));
            }
            if !full {
                t.blocks.clear();
            }
        }
        tp_core::turn::apply_compaction(
            &mut chunk.turns,
            &chunk.compaction,
            chunk.tracks_compaction,
        );
        let mut buf = tp_core::retrieval::WindowBuffer::new(want, budget_bytes);
        for (turn, turn_end) in chunk.turns.into_iter().zip(&chunk.turn_ends) {
            if *turn_end <= end {
                buf.push(turn);
            }
        }
        let (out, dropped) = buf.finish();
        let mut got = Retrieved::new(
            out,
            Coverage {
                // Older turns exist either way: dropped from the window, or
                // before it and never read.
                truncated: dropped > 0 || from > 0,
                degraded: None,
            },
        );
        got.next_offset = Some(chunk.new_offset.min(end));
        // Older turns are the dropped ones, or lie before the window.
        got.prev_offset = match dropped {
            0 => (from > 0).then_some(from),
            n => Some(chunk.turn_ends[n - 1]),
        };
        Ok(got)
    }

    fn adapter_for(&self, runtime_id: &str) -> Option<&dyn Adapter> {
        self.adapters
            .iter()
            .find(|a| a.id() == runtime_id)
            .map(|a| a.as_ref())
    }

    /// Runtimes in scope whose transcript root is not on this machine.
    ///
    /// "No sessions" and "no directory" are different answers, and only the
    /// first is about the corpus: a runtime not installed here, or whose home
    /// was moved by its environment variable, yields an empty result either
    /// way, so the result has to say which. Reported, never fatal: one absent
    /// root among several present is a partial answer, not a failed one.
    fn absent_roots(&self, scope: &Scope) -> Vec<String> {
        self.roots
            .iter()
            .filter(|(id, root)| {
                (scope.runtimes.is_empty() || scope.runtimes.iter().any(|r| r == id))
                    && self.adapter_for(id).is_some()
                    && !root.exists()
            })
            .map(|(id, root)| format!("{id} ({})", root.display()))
            .collect()
    }

    /// Layer 1: prune by mtime, runtime and folder before opening anything.
    ///
    /// Only the lower bound can prune here: mtime is the last write, so a file
    /// older than `since` holds no turn in the window, but a session active
    /// both inside and after the window carries a recent mtime, and an upper
    /// bound on it would drop the file being asked for. The upper bound is
    /// applied per turn.
    fn candidates(&self, scope: &Scope) -> Result<Vec<(String, SourceFile)>> {
        let since_ms = tp_core::now_ms().saturating_sub_ms(scope.since.as_millis() as i64);
        let folder = scope.folder_needle();
        let mut out = Vec::new();
        for (runtime_id, root) in &self.roots {
            if !scope.runtimes.is_empty() && !scope.runtimes.iter().any(|r| r == runtime_id) {
                continue;
            }
            let Some(adapter) = self.adapter_for(runtime_id) else {
                continue;
            };
            for src in adapter.discover(root)? {
                if src.mtime_ms < since_ms.get() {
                    continue;
                }
                if let Some(folder) = &folder {
                    if !in_folder(adapter, &src.path, folder) {
                        continue;
                    }
                }
                out.push((runtime_id.clone(), src));
            }
        }
        // Most-recent first: with a limit, the useful hits come back first.
        out.sort_by_key(|(_, src)| std::cmp::Reverse(src.mtime_ms));
        Ok(out)
    }
}

/// Fold "these runtimes are not installed here" into an existing note.
/// Appended rather than replacing: an absent root is additional context and
/// must not displace a coverage warning already in the note.
fn note_absent(degraded: Option<String>, absent: &[String]) -> Option<String> {
    if absent.is_empty() {
        return degraded;
    }
    let note = format!(
        "not searched — no transcript directory on this machine for: {}. \
         That is not 'no sessions': the runtime is either not installed here, \
         or its home was moved by the environment variable its descriptor names.",
        absent.join(", ")
    );
    Some(match degraded {
        Some(d) => format!("{d} {note}"),
        None => note,
    })
}

/// Fold "these transcripts are in a format this build cannot read" into a note.
fn note_refused(degraded: Option<String>, refused: &[String]) -> Option<String> {
    if refused.is_empty() {
        return degraded;
    }
    let note = format!(
        "some transcripts were SKIPPED, not searched: {}. Upgrade floonet, or \
         its descriptor, before reading this answer as complete.",
        refused.join("; ")
    );
    Some(match degraded {
        Some(d) => format!("{d} {note}"),
        None => note,
    })
}

/// Fold "these transcripts could not be opened" into a note.
fn note_unreadable(degraded: Option<String>, unreadable: &[String]) -> Option<String> {
    let Some(first) = unreadable.first() else {
        return degraded;
    };
    let note = format!(
        "{} transcript(s) could not be read and are missing from this answer: {first}{}",
        unreadable.len(),
        if unreadable.len() > 1 { ", …" } else { "" }
    );
    Some(match degraded {
        Some(d) => format!("{d} {note}"),
        None => note,
    })
}

/// Whether a transcript belongs to `folder`: by its path where the runtime
/// spells the directory in it, otherwise by the directory its head states.
/// Codex files its sessions by date, and Claude Code writes `-` for a
/// non-ASCII letter, so the path alone misses both. A file that cannot be
/// opened is kept, for the reader to report.
fn in_folder(adapter: &dyn Adapter, path: &std::path::Path, folder: &str) -> bool {
    path_matches_folder(path, folder)
        || head_of(adapter, path).map_or(true, |(_, cwd)| {
            cwd.is_some_and(|c| path_matches_folder(std::path::Path::new(&c), folder))
        })
}

/// Folder match: case-insensitive substring, against the transcript path both
/// literally and separator-normalized.
///
/// This prunes on the file path, before any file is opened, but the path is
/// the encoded form of the cwd while `sessions` displays the real one. The
/// slug comparison lets a displayed cwd be pasted back as the filter; a
/// literal-only match would answer "no sessions" for it.
fn path_matches_folder(path: &std::path::Path, folder: &str) -> bool {
    let hay = path.to_string_lossy().to_lowercase();
    let needle = folder.trim().to_lowercase();
    // The literal test widens the slug test; it never narrows it.
    hay.contains(&needle) || tp_core::folder_slug(&hay).contains(&tp_core::folder_slug(&needle))
}

/// Layer-2 pre-filter: does this raw line hold `needle_lower` anywhere,
/// case-insensitively? The caller lowercases the needle once; it is invariant
/// across every line of every file.
///
/// A false negative here drops a real hit, so the general path is
/// `to_lowercase`. The byte path is taken only when both sides are ASCII,
/// where `to_lowercase` is exactly ASCII case-folding; a non-ASCII line can
/// lowercase into ASCII (U+212A, U+0130), so a byte scan of it would miss.
fn line_contains_ci(line: &str, needle_lower: &str) -> bool {
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() && line.is_ascii() {
        let (lo, up) = (nb[0], nb[0].to_ascii_uppercase());
        return line
            .as_bytes()
            .windows(nb.len())
            .any(|w| (w[0] == lo || w[0] == up) && w.eq_ignore_ascii_case(nb));
    }
    line.to_lowercase().contains(needle_lower)
}

/// The part of a query to look for in raw lines: its longest run of characters
/// that a transcript holds as themselves. JSON writes a quote, a backslash and
/// a control character as escapes, some writers do the same to `<`, `>`, `&`
/// and `'`, and `$` is where an adapter may have added a prompt of its own.
/// Trimmed for the same reason. Empty when nothing is left to look for.
fn raw_needle(query: &str) -> String {
    query
        .split(|c: char| c.is_control() || "\"\\<>&'$".contains(c))
        .map(str::trim)
        .max_by_key(|s| s.len())
        .unwrap_or_default()
        .to_lowercase()
}

/// Layer 2 for one line: may a field parsed from it hold the query? A line
/// that writes characters as `\uXXXX` may hold any non-ASCII text.
fn line_may_hold(line: &str, raw_needle: &str) -> bool {
    line_contains_ci(line, raw_needle) || (!raw_needle.is_ascii() && line.contains("\\u"))
}

/// Case-insensitive substring search returning a byte offset into `hay`.
///
/// `hay.to_lowercase().find(..)` cannot serve: `to_lowercase` does not
/// preserve byte length (U+212A shrinks, U+0130 grows), so its index can land
/// mid-codepoint in the original and panic on slicing.
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let needle_lower = needle.to_lowercase();
    // Upper bound, in characters, on how much of `hay` the needle can span:
    // lowercasing never merges characters. One extra because `to_lowercase` is
    // context-sensitive (final-sigma), so the character after the span must be
    // present for the fold to match a whole-string fold.
    let span = needle_lower.chars().count() + 1;

    // Walk real char boundaries of `hay`, lowercasing only a needle-length span
    // at each, so the offset stays anchored to `hay`. Lowercasing the whole
    // suffix at every position would be quadratic in the field length, and
    // fields are uncapped.
    hay.char_indices()
        .find(|(i, _)| {
            let rest = &hay[*i..];
            let end = rest
                .char_indices()
                .nth(span)
                .map_or(rest.len(), |(byte, _)| byte);
            rest[..end].to_lowercase().starts_with(&needle_lower)
        })
        .map(|(i, _)| i)
}

fn excerpt_around(text: &str, query: &str, re: Option<&Regex>) -> String {
    let found = match re {
        Some(r) => r.find(text).map(|m| m.start()),
        None => find_ci(text, query),
    };
    let Some(idx) = found else {
        return text.chars().take(EXCERPT_RADIUS * 2).collect();
    };
    // `idx` is a real boundary of `text`, so these slices are safe.
    let start = text[..idx]
        .char_indices()
        .rev()
        .nth(EXCERPT_RADIUS)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let end = text[idx..]
        .char_indices()
        .nth(EXCERPT_RADIUS * 2)
        .map(|(i, _)| idx + i)
        .unwrap_or(text.len());
    let mut s = String::new();
    if start > 0 {
        s.push('…');
    }
    s.push_str(text[start..end].trim());
    if end < text.len() {
        s.push('…');
    }
    s
}

fn matches(hay: &str, query: &str, re: Option<&Regex>) -> bool {
    match re {
        Some(r) => r.is_match(hay),
        // Same predicate as `find_ci`, so "matched" and "can locate it for the
        // excerpt" never disagree.
        None => find_ci(hay, query).is_some(),
    }
}

impl RetrievalProvider for ScanProvider {
    fn name(&self) -> &'static str {
        "scan"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            unscoped_ok: false, // an unscoped scan opens the whole corpus; warn the caller
            regex: true,        // evaluated per-line against the real text
            // Reads transcripts where they lie, so a deleted file is a hole
            // this provider can describe but not fill.
            reports_unscannable: true,
        }
    }

    fn search(&self, q: &Query, scope: &Scope) -> Result<Retrieved<RawHit>> {
        let started = std::time::Instant::now();
        let re = if q.regex {
            Some(Regex::new(&q.text)?)
        } else {
            None
        };
        // Hoisted: the layer-2 pre-filter runs on every line of every file.
        let raw_needle = raw_needle(&q.text);
        let absent = self.absent_roots(scope);
        let candidates = self.candidates(scope)?;
        let window = scope.range_ms(tp_core::now_ms());
        let mut coverage = Coverage::default();
        let total = candidates.len();
        // Counted from the start of the search, discovery included: the
        // caller's clock does not know which part it is waiting on.
        let deadline = q.budget.map(|b| (started + b, b));
        let mut out_of_time: Option<usize> = None;

        // Every candidate is opened. A file-count cap would drop the oldest
        // mtimes, which are the finished sessions, and a query's window says
        // nothing about when a file was last written.
        let mut hits = Vec::new();
        let mut refused: Vec<String> = Vec::new();
        let mut unreadable: Vec<String> = Vec::new();
        'outer: for (i, (runtime_id, src)) in candidates.iter().enumerate() {
            if deadline.is_some_and(|(at, _)| std::time::Instant::now() >= at) {
                out_of_time = Some(i);
                break;
            }
            let Some(adapter) = self.adapter_for(runtime_id) else {
                continue;
            };
            // A file stamped in time order is read from where the window
            // starts, not from byte 0; the head is read apart, for what only
            // it holds.
            let start = tail_start(adapter, &src.path, window.0);
            let Ok(content) = read_from(&src.path, start) else {
                unreadable.push(src.path.display().to_string());
                continue;
            };
            let (first_line, head_cwd) = match start {
                0 => read_head(adapter, content.as_bytes()),
                _ => match std::fs::File::open(&src.path) {
                    Ok(f) => read_head(adapter, std::io::BufReader::new(f)),
                    Err(_) => continue,
                },
            };
            // A format this build was not written against is refused, not
            // parsed: a descriptor's paths describe one version and under-read
            // another silently. Skipping and saying so cannot be mistaken for
            // an empty session.
            if let Some(why) = first_line
                .as_deref()
                .and_then(|l| adapter.unsupported_reason(l))
            {
                if !refused.contains(&why) {
                    refused.push(why);
                }
                continue;
            }

            let session_id =
                SessionId::new(&self.machine_id, runtime_id, &src.native_id).to_string();
            // `cwd` is probed in the head, before the prefilter: a runtime may
            // state it once, at the start, and a head that does not hold the
            // needle must not leave the file's hits without a directory. The
            // loop below still probes survivors.
            let mut cwd: Option<String> = head_cwd;
            // Hits from this file, held back until the whole file has been
            // seen: their `surface` cannot be known any earlier.
            let mut file_hits: Vec<(RawHit, Option<String>)> = Vec::new();

            for (n, line) in content.lines().enumerate() {
                // A file can be hundreds of megabytes: the clock is read inside
                // it too, but not on every line.
                if n % 1024 == 1023
                    && deadline.is_some_and(|(at, _)| std::time::Instant::now() >= at)
                {
                    out_of_time = Some(i);
                    break;
                }
                if line.is_empty() {
                    continue;
                }
                // Layer 2, substring queries only.
                if re.is_none() && !line_may_hold(line, &raw_needle) {
                    continue;
                }
                if cwd.is_none() {
                    cwd = adapter.cwd_of_line(line);
                }
                // Layer 3: parse only survivors, through the adapter so every
                // reader agrees on format quirks.
                let Some(turn) = adapter.parse_line(line) else {
                    continue;
                };
                // Per-turn window: the mtime prune is per file, and a
                // long-lived session would otherwise contribute hits from
                // outside the window.
                if !in_window(turn.ts, window) {
                    continue;
                }

                let mut hit_field: Option<String> = None;
                if matches(&turn.text, &q.text, re.as_ref()) {
                    hit_field = Some(turn.text.clone());
                } else if q.include_thinking && matches(&turn.thinking, &q.text, re.as_ref()) {
                    hit_field = Some(turn.thinking.clone());
                } else if let Some(tc) = turn
                    .tool_calls
                    .iter()
                    .find(|t| matches(&t.name, &q.text, re.as_ref()))
                {
                    hit_field = Some(format!("[tool] {}", tc.name));
                }

                // Scrub the whole field before cutting the excerpt: rules
                // anchored on a closing delimiter (the `"` of an access token,
                // the `-----END` of a private key) no-op once the window cuts
                // the closer off. `Retrieval` scrubs again downstream; this is
                // the pass that sees the full text.
                let hit_field = hit_field.map(|f| tp_ingest::redact::scrub(&f));

                if let Some(field) = hit_field {
                    file_hits.push((
                        RawHit {
                            at: TurnRef {
                                session_id: session_id.clone(),
                                ts: turn.ts,
                                seq: None,
                                uuid: turn.prov.uuid.clone(),
                            },
                            machine_id: self.machine_id.clone(),
                            cwd: cwd.clone(),
                            role: turn.role,
                            excerpt: excerpt_around(&field, &q.text, re.as_ref()),
                            sidechain: turn.prov.sidechain,
                            // Resolved below, once the whole file has been seen.
                            surface: tp_core::turn::Surface::Unknown,
                        },
                        turn.prov.uuid.clone(),
                    ));
                    if hits.len() + file_hits.len() >= q.limit {
                        coverage.truncated = true;
                        break;
                    }
                }
            }

            // Resolve `surface`, only for files that produced hits. The line
            // loop cannot answer it: a compaction marker is not a turn and
            // flows past `parse_line`, and a marker near the end supersedes
            // turns matched near the start. So hit-bearing files get the
            // parse and `apply_compaction` the turns path uses, and each hit
            // is matched back by uuid, falling back to timestamp for runtimes
            // without one. At most `q.limit` files pay this.
            //
            // From `start`, not byte 0: a marker before it supersedes only
            // turns before it (a positional boundary counts the turns ahead of
            // the marker, an anchored one names a turn ahead of it), and every
            // hit is at or after `start`. A marker after it counts or anchors
            // the same turns whether or not the earlier ones were parsed.
            if !file_hits.is_empty() {
                if let Ok(mut chunk) = adapter.parse_from(&src.path, start) {
                    tp_core::turn::apply_compaction(
                        &mut chunk.turns,
                        &chunk.compaction,
                        chunk.tracks_compaction,
                    );
                    for (hit, uuid) in &mut file_hits {
                        let found = match uuid {
                            Some(u) => chunk
                                .turns
                                .iter()
                                .find(|t| t.prov.uuid.as_deref() == Some(u.as_str())),
                            None => chunk.turns.iter().find(|t| t.ts == hit.at.ts),
                        };
                        if let Some(t) = found {
                            hit.surface = t.surface;
                        }
                        // Unmatched stays Unknown, never promoted to Current.
                    }
                }
                hits.extend(file_hits.into_iter().map(|(h, _)| h));
            }
            if coverage.truncated || out_of_time.is_some() {
                break 'outer;
            }
        }
        if let (Some(covered), Some((_, budget))) = (out_of_time, deadline) {
            coverage.truncated = true;
            coverage.degraded = Some(format!(
                "time budget of {:.0}s spent: {covered} of {total} candidate files were \
                 searched in full (most recently written first; one more may have been cut \
                 short). The rest were not searched — narrow with since/folder, \
                 or raise the budget, before reading this as complete.",
                budget.as_secs_f64()
            ));
        }
        coverage.degraded = note_unreadable(
            note_refused(note_absent(coverage.degraded, &absent), &refused),
            &unreadable,
        );
        Ok(Retrieved::new(hits, coverage))
    }

    fn sessions(&self, scope: &Scope, limit: usize) -> Result<Retrieved<SessionRow>> {
        let absent = self.absent_roots(scope);
        let candidates = self.candidates(scope)?;
        let window = scope.range_ms(tp_core::now_ms());
        let mut coverage = Coverage::default();
        let mut rows = Vec::new();
        let mut examined = 0usize;
        let mut refused: Vec<String> = Vec::new();
        let mut unreadable: Vec<String> = Vec::new();
        for (runtime_id, src) in candidates.iter() {
            if rows.len() >= limit {
                break;
            }
            let Some(adapter) = self.adapter_for(runtime_id) else {
                continue;
            };
            examined += 1;
            match head_of(adapter, &src.path) {
                Err(_) => {
                    unreadable.push(src.path.display().to_string());
                    continue;
                }
                Ok((first, _)) => {
                    if let Some(why) = first.and_then(|l| adapter.unsupported_reason(&l)) {
                        if !refused.contains(&why) {
                            refused.push(why);
                        }
                        continue;
                    }
                }
            }

            // "Active in the window" is decided by turn timestamps, not mtime:
            // mtime is the file's last write, which can be seconds newer than
            // its last turn. Affordable because the loop stops at `limit` and
            // candidates arrive mtime-ordered, so on the order of `limit`
            // files are parsed.
            let Some(last_turn_at) = last_ts_in_window(adapter, &src.path, window) else {
                continue; // no turns in the window: not active for this query
            };
            let last_turn_at = Some(last_turn_at);

            // Read only enough to recover cwd + title; never the whole file.
            let (cwd, title) = head_meta(adapter, &src.path);
            rows.push(SessionRow {
                id: SessionId::new(&self.machine_id, runtime_id, &src.native_id).to_string(),
                runtime_id: runtime_id.clone(),
                cwd,
                title,
                last_turn_at,
                turn_count: None, // counting means parsing the whole file
            });
        }
        // Most-recently-active first is the contract; candidates were sorted
        // by mtime, which is not the same key.
        rows.sort_by_key(|r| std::cmp::Reverse(r.last_turn_at));
        coverage.truncated = candidates.len() > examined;
        coverage.degraded = note_unreadable(
            note_refused(note_absent(coverage.degraded, &absent), &refused),
            &unreadable,
        );
        Ok(Retrieved::new(rows, coverage))
    }

    fn turns(
        &self,
        session: &SessionId,
        at: TurnCursor,
        include_thinking: bool,
        full: bool,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Retrieved<NormalizedTurn>> {
        let empty = || {
            Retrieved::new(
                Vec::new(),
                Coverage {
                    truncated: false,
                    degraded: None,
                },
            )
        };
        // "I looked and there is nothing" and "I cannot look here" are the
        // same empty vector and must not be the same answer: these returns
        // carry `degraded` so a provider limitation is never reported as an
        // empty corpus. `Capabilities` has no flag for "cannot see that
        // runtime", so the note is the only signal.
        let unreadable = |why: String| {
            Retrieved::new(
                Vec::new(),
                Coverage {
                    truncated: false,
                    degraded: Some(why),
                },
            )
        };
        let Some(adapter) = self.adapter_for(&session.runtime_id) else {
            return Ok(unreadable(format!(
                // Attributes the emptiness to floonet, not the session, and
                // names no fallback route: there is none.
                "runtime '{}' has no descriptor on this machine, so a scan \
                 cannot read it — this is NOT an empty session, and floonet \
                 cannot tell you what is in it by any route. Add a descriptor \
                 under install/runtimes.d to make it readable.",
                session.runtime_id
            )));
        };
        let Some((_, root)) = self.roots.iter().find(|(r, _)| *r == session.runtime_id) else {
            return Ok(unreadable(format!(
                // Nothing writes turns into floonet by any other path, so a
                // runtime with no transcript on disk is simply unreadable.
                "runtime '{}' has no transcript root on this machine, so there \
                 is nothing for a scan to read. This answer is empty for a \
                 reason that has nothing to do with the session, and no other \
                 route will show it: floonet reads transcripts and keeps no \
                 copy of its own.",
                session.runtime_id
            )));
        };
        // `locate`, not `discover().find()`: reading one session must not cost
        // an enumeration of every session on the machine.
        let mut files = adapter.locate_all(root, &session.native_id)?.into_iter();
        let Some(src) = files.next() else {
            return Ok(empty());
        };
        // An offset belongs to one file, so one file is read, and the others
        // are named.
        let elsewhere = files.next().map(|other| {
            format!(
                "this session id has turns in more than one transcript; this answer is from \
                 the last one written, and {} is not in it",
                other.path.display()
            )
        });
        match head_of(adapter, &src.path) {
            Err(e) => {
                return Ok(unreadable(format!(
                    "the transcript {} could not be read: {e}",
                    src.path.display()
                )))
            }
            Ok((first, _)) => {
                if let Some(why) = first.and_then(|l| adapter.unsupported_reason(&l)) {
                    return Ok(unreadable(format!(
                        "this transcript was not read: {why}. Upgrade floonet, or its descriptor."
                    )));
                }
            }
        }
        // `parse_from`, not a per-line `parse_line` loop: a compaction marker
        // is not a turn and flows past `parse_line`, so only a whole-file
        // parse yields the boundary list and `tracks_compaction` that
        // `apply_compaction` needs to answer `surface`.
        //
        // An offset cursor is the exception: it asks only for what was written
        // after a point, so it reads only the tail. Compaction boundaries
        // before that point cannot matter to turns after it.
        let from = match at {
            TurnCursor::AfterOffset(off) => off,
            _ => 0,
        };
        if let TurnCursor::Tail { before_offset } = at {
            let mut got = self.tail(
                adapter,
                &src,
                before_offset,
                include_thinking,
                full,
                limit,
                budget_bytes,
            )?;
            got.coverage.degraded = elsewhere;
            return Ok(got);
        }
        // An offset counts bytes of the text, which for a compressed
        // transcript is not the size of the file.
        let size = if from > 0 && tp_ingest::source::is_compressed(&src.path) {
            tp_ingest::source::read_bytes(&src.path)?.len() as u64
        } else {
            src.size
        };
        if from > size {
            return Ok(unreadable(format!(
                "offset {from} is past the end of this transcript ({} bytes): it \
                 belongs to another transcript, or this one was rewritten. Read \
                 again without an offset.",
                size
            )));
        }
        let mut chunk = adapter.parse_from(&src.path, from)?;
        // Thinking is opt-in at read time. Dropped here rather than at each
        // push site: the parse has to read the field anyway, so this is where
        // "parsed" becomes "returned".
        for t in &mut chunk.turns {
            if !include_thinking {
                t.thinking.clear();
                t.blocks
                    .retain(|b| !matches!(b, tp_core::turn::Block::Thinking(_)));
            }
            if !full {
                t.blocks.clear();
            }
        }
        tp_core::turn::apply_compaction(
            &mut chunk.turns,
            &chunk.compaction,
            chunk.tracks_compaction,
        );
        // A windowed read keeps the newest turns, so it cannot stop early. A
        // forward read keeps the oldest and stops as soon as the budget is spent.
        let mut prev_offset = None;
        let (out, truncated, next_offset) = if let TurnCursor::Window { before_offset, .. } = at {
            let mut buf = tp_core::retrieval::WindowBuffer::new(limit, budget_bytes);
            let mut ends = Vec::new();
            for (turn, end) in chunk.turns.into_iter().zip(chunk.turn_ends) {
                if !at.admits_ts(turn.ts) || before_offset.is_some_and(|b| end > b) {
                    continue;
                }
                buf.push(turn);
                ends.push(end);
            }
            // What a window dropped is older than what it kept, so reading
            // forward continues from the end of the file.
            let (out, dropped) = buf.finish();
            prev_offset = dropped.checked_sub(1).map(|i| ends[i]);
            (
                out,
                dropped > 0,
                before_offset.map_or(chunk.new_offset, |b| b.min(chunk.new_offset)),
            )
        } else {
            let mut out = Vec::new();
            let mut used = 0usize;
            let mut truncated = false;
            // Where reading forward continues: the end of the file, unless the
            // read stops early, and then just past the last turn it kept.
            let mut next = chunk.new_offset;
            let ends = chunk.turn_ends;
            // Reaching the limit does not mean something was left behind: a
            // session with exactly `limit` turns is complete. One turn past
            // the limit is admitted as the probe, then truncated below.
            let mut last_kept = None;
            for (i, turn) in chunk.turns.into_iter().enumerate() {
                if !at.admits_ts(turn.ts) {
                    continue;
                }
                // Budget first: `admit_turn` caps the turn and reports whether
                // it fit.
                if !tp_core::retrieval::admit_turn(&mut out, turn, &mut used, budget_bytes) {
                    truncated = true;
                    break;
                }
                // `>` is the +1 probe; `max(1)` keeps `limit = 0` meaning "at
                // least one turn", never an empty result that reads as an
                // empty session.
                if out.len() > limit.max(1) {
                    truncated = true;
                    out.truncate(limit.max(1));
                    break;
                }
                last_kept = Some(i);
            }
            if truncated {
                // `admit_turn` always keeps the first turn, so a truncated read
                // kept one; `from` is only the unreachable fallback.
                next = last_kept.map_or(from, |i| ends[i]);
            }
            (out, truncated, next)
        };
        let mut got = Retrieved::new(
            out,
            Coverage {
                truncated,
                degraded: elsewhere,
            },
        );
        got.next_offset = Some(next_offset);
        got.prev_offset = prev_offset;
        Ok(got)
    }
}

/// `true` when `ts` falls inside `(since, until)`; `until` is exclusive.
///
/// A turn with no timestamp cannot be placed in a window. It is kept only
/// when there is no upper bound, where the file-level mtime prune already
/// stands in for `since`.
fn in_window(ts: Option<i64>, (since, until): (i64, Option<i64>)) -> bool {
    match ts {
        Some(ts) => ts >= since && until.is_none_or(|u| ts < u),
        None => until.is_none(),
    }
}

/// The latest turn timestamp inside the window, or `None` if the session has
/// no turns there. Costs a full parse of the file.
fn last_ts_in_window(
    adapter: &dyn Adapter,
    path: &std::path::Path,
    window: (i64, Option<i64>),
) -> Option<i64> {
    let content = tp_ingest::source::read_text(path).ok()?;
    content
        .lines()
        .filter_map(|l| adapter.parse_line(l))
        .filter(|t| in_window(t.ts, window))
        .filter_map(|t| t.ts)
        .max()
}

/// `(cwd, title)` for a transcript. Two kinds of title exist: one the runtime
/// states as its own entry (`adapter::title_of_line`), and the fallback, the
/// first user message truncated. The stated one wins and is looked for over
/// the whole file, since a rename can land anywhere; cwd and the fallback are
/// bounded to the head.
fn head_meta(adapter: &dyn Adapter, path: &std::path::Path) -> (Option<String>, Option<String>) {
    let Ok(content) = tp_ingest::source::read_text(path) else {
        return (None, None);
    };
    let mut cwd = None;
    let mut derived: Option<String> = None;
    let mut stated: Option<(tp_core::turn::TitleSource, String)> = None;

    for (i, line) in content.lines().enumerate() {
        // A stated title may be appended at any point; it is the only reason
        // to keep reading past the head.
        if let Some((source, t)) = adapter.title_of_line(line) {
            let better = match (&stated, source) {
                // A person's title outranks a model's, whatever order they
                // were appended in.
                (Some((tp_core::turn::TitleSource::User, _)), tp_core::turn::TitleSource::Ai) => {
                    false
                }
                // Otherwise the last statement wins: a rename replaces itself.
                _ => true,
            };
            if better && !t.trim().is_empty() {
                stated = Some((source, tp_ingest::redact::scrub(&t)));
            }
        }

        if i >= HEAD_LINES {
            continue;
        }
        if cwd.is_none() {
            cwd = adapter.cwd_of_line(line);
        }
        if derived.is_none() {
            if let Some(t) = adapter.parse_line(line) {
                if matches!(t.role, tp_core::turn::Role::User) && !t.text.is_empty() {
                    // Scrub before truncating: same delimiter-anchored rule
                    // hazard as the search excerpt.
                    derived = Some(
                        tp_ingest::redact::scrub(&t.text)
                            .chars()
                            .take(tp_ingest::adapter::jsonl::TITLE_CHARS)
                            .collect(),
                    );
                }
            }
        }
    }

    (cwd, stated.map(|(_, t)| t).or(derived))
}

/// How much older than the window a record may be and still sit among records
/// inside it. A compaction replay, a queued operation or a subagent can land a
/// stamp behind its neighbours; ten minutes is longer than any such gap seen
/// in a transcript, and a wrong guess costs only a longer read.
const WINDOW_SLACK_MS: i64 = 10 * 60 * 1000;

/// Where to start reading `path` to see every record stamped at or after
/// `since_ms`: byte 0 unless the adapter's records carry stamps to walk back
/// by, and the file is not compressed (a compressed file has no offset to
/// seek to). Any failure to walk reads from the start, which is slow, not wrong.
fn tail_start(adapter: &dyn Adapter, path: &std::path::Path, since_ms: i64) -> u64 {
    if tp_ingest::source::is_compressed(path) {
        return 0;
    }
    tp_ingest::source::window_start(path, since_ms - WINDOW_SLACK_MS, &|l| adapter.line_ts(l))
        .map_or(0, |w| w.offset)
}

/// A transcript's text from byte `start`, lossily decoded.
fn read_from(path: &std::path::Path, start: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    if start == 0 {
        return tp_ingest::source::read_text(path);
    }
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The first non-empty line, and the working directory: the first record in
/// the opening `HEAD_LINES` that states one. Both come from the start of a
/// session, which a read from the window's start does not include.
fn read_head(
    adapter: &dyn Adapter,
    mut reader: impl std::io::BufRead,
) -> (Option<String>, Option<String>) {
    let (mut first, mut cwd) = (None, None);
    let mut buf = Vec::new();
    for _ in 0..HEAD_LINES {
        buf.clear();
        if !matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if line.is_empty() {
            continue;
        }
        if first.is_none() {
            first = Some(line.to_string());
        }
        cwd = adapter.cwd_of_line(line);
        if cwd.is_some() {
            break;
        }
    }
    (first, cwd)
}

/// `read_head` of a transcript on disk, compressed or not.
fn head_of(
    adapter: &dyn Adapter,
    path: &std::path::Path,
) -> std::io::Result<(Option<String>, Option<String>)> {
    if tp_ingest::source::is_compressed(path) {
        return Ok(read_head(
            adapter,
            tp_ingest::source::read_bytes(path)?.as_slice(),
        ));
    }
    let file = std::fs::File::open(path)?;
    Ok(read_head(adapter, std::io::BufReader::new(file)))
}

/// How far into a file the cwd and the fallback title are looked for. Both
/// come from the opening of a session, so they are either in the head or absent.
const HEAD_LINES: usize = 200;

/// The offset of the first line that starts at or after `at`: `at` itself
/// when it is 0 or right after a newline, otherwise just past the next one,
/// or the end of the file when the rest is one unfinished line.
fn line_start_at_or_after(path: &std::path::Path, at: u64) -> Result<u64> {
    use std::io::{Read, Seek, SeekFrom};
    if at == 0 {
        return Ok(0);
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(at - 1))?;
    let mut pos = at - 1;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(pos);
        }
        if let Some(i) = buf[..n].iter().position(|b| *b == b'\n') {
            return Ok(pos + i as u64 + 1);
        }
        pos += n as u64;
    }
}

#[cfg(test)]
mod find_ci_tests {
    use super::find_ci;

    /// The span-bounded search must agree exactly with the naive whole-suffix
    /// definition: the caller slices `hay` at the returned offset, and case
    /// folding can change a character's byte length.
    #[test]
    fn find_ci_agrees_with_the_naive_definition() {
        fn naive(hay: &str, needle: &str) -> Option<usize> {
            if needle.is_empty() {
                return Some(0);
            }
            let n = needle.to_lowercase();
            hay.char_indices()
                .find(|(i, _)| hay[*i..].to_lowercase().starts_with(&n))
                .map(|(i, _)| i)
        }
        for (hay, needle) in [
            ("hello world", "WORLD"),
            ("HELLO world", "hello"),
            ("", "x"),
            ("abc", ""),
            ("abc", "abcd"),
            ("aaa", "aa"),
            ("→ → → floonet ←", "TELEPORT"),
            ("STRASSE", "strasse"),
            ("İstanbul", "istanbul"),
            ("no match here", "zzq"),
            ("émile ÉMILE", "ÉMILE"),
            ("ΣΟΦΟΣ", "σοφος"),
        ] {
            assert_eq!(
                find_ci(hay, needle),
                naive(hay, needle),
                "find_ci disagreed on ({hay:?}, {needle:?})"
            );
            if let Some(i) = find_ci(hay, needle) {
                assert!(hay.is_char_boundary(i), "offset {i} is not a char boundary");
            }
        }
    }

    /// Growing the input must not grow the work quadratically. The bound is
    /// generous: it catches a quadratic shape, not a number for one machine.
    #[test]
    fn a_non_matching_field_does_not_cost_quadratic_time() {
        let make = |kb: usize| -> String { "build log line noise ".repeat(kb * 1024 / 21) };
        let time = |s: &str| {
            let t = std::time::Instant::now();
            assert_eq!(find_ci(s, "zzq-no-such-token"), None);
            t.elapsed()
        };
        let small = time(&make(50));
        let big = time(&make(200)); // 4x the input
        assert!(
            big < small * 20,
            "4x input cost {big:?} vs {small:?} — that is the quadratic shape returning"
        );
    }
}
