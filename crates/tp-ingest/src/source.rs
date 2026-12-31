//! Reading a transcript off disk, whatever physical encoding it is in.
//!
//! A compressed transcript is a concatenation of zstd frames, one appended per
//! write batch, so it is decoded frame by frame until the remainder no longer
//! starts with a frame magic. A single-frame decoder would return `Ok` with
//! the first frame's bytes and silently stop.
//!
//! A remainder that is not a frame magic is left unread: a frame still being
//! written is not yet a frame, and the next pass re-reads it whole. This is
//! the same torn-tail rule `jsonl::read_chunk` applies to a partial line.

use std::io::Read;
use std::path::Path;

/// The four bytes every zstd frame starts with (0xFD2FB528, little-endian).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Whether this path names a compressed transcript, by extension.
pub fn is_compressed(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("zst") | Some("zstd")
    )
}

/// Every frame in a concatenated zstd stream, decoded in order.
///
/// A frame that fails to decode ends the walk and keeps what came before it:
/// a half-written frame has a valid magic and a truncated body, and failing
/// the whole read would discard every complete frame ahead of it. The cost is
/// that a torn tail and mid-stream corruption are indistinguishable; both
/// yield the prefix. Only a failure on the first frame propagates, because an
/// empty result would misdescribe a file that is not a zstd stream at all.
fn decode_frames(mut rest: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    while rest.len() >= 4 && rest[..4] == ZSTD_MAGIC {
        let before = rest.len();
        let decoded = ruzstd::StreamingDecoder::new(rest)
            .map_err(|e| std::io::Error::other(e.to_string()))
            .and_then(|mut dec| {
                let mut buf = Vec::new();
                dec.read_to_end(&mut buf)?;
                Ok((buf, dec.into_inner()))
            });
        match decoded {
            Ok((buf, remainder)) => {
                out.extend_from_slice(&buf);
                rest = remainder;
            }
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => break,
        }
        // A frame that consumed nothing ends the walk; retrying would spin
        // forever on a crafted input.
        if rest.len() >= before {
            break;
        }
    }
    Ok(out)
}

/// A transcript's bytes, decompressed if it is stored compressed.
///
/// Bytes, not `String`: a live transcript can be torn mid-write in the middle
/// of a multi-byte character, so the caller splits on newlines itself rather
/// than validating the whole buffer up front.
pub fn read_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let raw = std::fs::read(path)?;
    if is_compressed(path) {
        decode_frames(&raw)
    } else {
        Ok(raw)
    }
}

/// A transcript's text, lossily decoded. For readers that only want lines and
/// carry no torn-tail obligation.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&read_bytes(path)?).into_owned())
}

/// The bytes just before `offset`. A reader that resumes at an offset compares
/// them first: a file rewritten in place and grown looks like an append by its
/// size alone. `None` when they cannot be read.
pub fn bytes_before(path: &Path, offset: u64) -> Option<Vec<u8>> {
    use std::io::{Seek as _, SeekFrom};
    const BYTES: u64 = 256;
    let from = offset.saturating_sub(BYTES);
    if is_compressed(path) {
        let all = read_bytes(path).ok()?;
        return Some(all.get(from as usize..offset as usize)?.to_vec());
    }
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0; (offset - from) as usize];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The first line, where a format states its version.
pub fn first_line(path: &Path) -> std::io::Result<String> {
    use std::io::BufRead as _;
    let mut line = Vec::new();
    if is_compressed(path) {
        line = read_bytes(path)?;
        if let Some(end) = line.iter().position(|b| *b == b'\n') {
            line.truncate(end);
        }
    } else {
        std::io::BufReader::new(std::fs::File::open(path)?).read_until(b'\n', &mut line)?;
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Where `window_start` stopped, and what it cost to get there.
#[derive(Debug, Clone, Copy)]
pub struct WindowStart {
    /// A line start: everything before it is taken to be older than the window.
    pub offset: u64,
    pub bytes_read: u64,
}

/// How far apart the probes are. A probe reads a handful of lines, so the cost
/// of the whole walk is the window's size divided by this, not the file's.
const PROBE_STRIDE: u64 = 256 * 1024;
/// Timestamped lines a probe reads at most; all of them older than the cutoff
/// makes it an older probe. A stride of very long records holds fewer.
const PROBE_LINES: usize = 8;
/// Consecutive older probes that end the walk: 8 MB of old records. The longest
/// run seen inside a window, in 7,000 real transcripts, was 5.8 MB.
const OLDER_PROBES: usize = 32;
/// How many of those are read all the same, for a newer record between probes.
const GUARD_PROBES: usize = 2;

/// Where to start reading an append-only JSONL transcript to see every record
/// stamped at or after `cutoff_ms`, found by walking backwards from the end.
///
/// A transcript is written in time order, so the bytes before the window are
/// the bulk of a long-lived session and never need reading. Order is only
/// roughly true though: a compaction replay, a queued operation or a subagent
/// can land a record stamped earlier than its neighbours. So one old record
/// proves nothing. A probe is old only when its first `PROBE_LINES`
/// timestamped lines are all older than the cutoff, and the walk stops only
/// after `OLDER_PROBES` such probes a stride apart. The offset returned is the
/// `GUARD_PROBES`th of them, so the unread region is at least a stride of old
/// records behind it, and looking further back costs probes, not reading. Lines `ts_of` cannot stamp say nothing and are skipped, and a
/// file that never yields a stamp is read from the start. The caller picks the
/// cutoff, and widens it by its own slack for how disordered the runtime is.
///
/// A run of old records longer than all the probes together, sitting inside
/// the window, would still end the walk early.
pub fn window_start(
    path: &Path,
    cutoff_ms: i64,
    ts_of: &dyn Fn(&str) -> Option<i64>,
) -> std::io::Result<WindowStart> {
    use std::io::{BufRead, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut bytes_read = 0u64;
    // Everything at or after `pos` has been looked at.
    let mut pos = size;
    let mut older = 0usize;
    // Where the run of older probes being walked would have the read start.
    let mut offset = 0;
    while pos > 0 {
        let from = pos.saturating_sub(PROBE_STRIDE);
        // The first line that starts inside [from, pos). Byte `from - 1` is
        // read too: a newline there makes `from` itself a line start.
        let start = if from == 0 {
            Some(0)
        } else {
            let mut at = from - 1;
            let mut found = None;
            let mut block = [0u8; 8192];
            while at < pos && found.is_none() {
                let want = block.len().min((pos - at) as usize);
                file.seek(SeekFrom::Start(at))?;
                file.read_exact(&mut block[..want])?;
                bytes_read += want as u64;
                found = block[..want]
                    .iter()
                    .position(|b| *b == b'\n')
                    .map(|i| at + i as u64 + 1)
                    .filter(|s| *s < pos);
                at += want as u64;
            }
            found
        };
        let Some(start) = start else {
            // One record longer than the stride: keep walking.
            pos = from;
            continue;
        };

        file.seek(SeekFrom::Start(start))?;
        let mut reader = std::io::BufReader::new(&mut file);
        let (mut at, mut seen, mut all_older) = (start, 0usize, true);
        let mut buf = Vec::new();
        while at < pos && seen < PROBE_LINES {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            at += n as u64;
            bytes_read += n as u64;
            let line = String::from_utf8_lossy(&buf);
            if let Some(ts) = ts_of(line.trim_end()) {
                seen += 1;
                all_older &= ts < cutoff_ms;
            }
        }
        // A probe with no stamped line is neither evidence nor a reset.
        if seen > 0 {
            if all_older {
                older += 1;
                if older == GUARD_PROBES {
                    offset = start;
                }
                if older >= OLDER_PROBES {
                    break;
                }
            } else {
                older = 0;
                offset = 0;
            }
        }
        pos = start;
    }
    Ok(WindowStart { offset, bytes_read })
}

#[cfg(test)]
mod window_start_tests {
    use super::*;

    fn ts_of(line: &str) -> Option<i64> {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()?
            .get("ts")?
            .as_i64()
    }

    /// One record per entry; `None` is a record with no timestamp at all.
    fn write(dir: &tempfile::TempDir, ts: &[Option<i64>]) -> (std::path::PathBuf, Vec<u64>) {
        let mut body = String::new();
        let mut starts = Vec::new();
        for (i, t) in ts.iter().enumerate() {
            starts.push(body.len() as u64);
            match t {
                Some(t) => {
                    body.push_str(&format!("{{\"ts\":{t},\"pad\":\"{}\"}}\n", "x".repeat(40)))
                }
                None => body.push_str(&format!("{{\"n\":{i}}}\n")),
            }
        }
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, body).unwrap();
        (path, starts)
    }

    /// The only contract that matters: no line at or after the cutoff may sit
    /// before the returned offset. Local disorder (a replayed older record
    /// after newer ones) is what the stop rule has to survive; tails of
    /// different lengths move where the probes land relative to it.
    #[test]
    fn no_line_inside_the_window_is_left_before_the_offset() {
        let cutoff = 100_000;
        for recent in [0, 40, 400, 1_500, 4_000, 9_000] {
            let dir = tempfile::tempdir().unwrap();
            let mut ts: Vec<Option<i64>> = (0..12_000).map(|i| Some(1_000 + i)).collect();
            ts.extend([
                Some(cutoff + 5),
                Some(cutoff - 50), // replayed, older than the cutoff
                Some(cutoff + 9),
                None,
                Some(cutoff - 20),
                Some(cutoff + 30),
                Some(cutoff + 31),
            ]);
            ts.extend((0..recent).map(|i| Some(cutoff + 100 + i)));
            let (path, starts) = write(&dir, &ts);
            let got = window_start(&path, cutoff, &ts_of).unwrap();
            for (t, start) in ts.iter().zip(&starts) {
                if t.is_some_and(|t| t >= cutoff) {
                    assert!(
                        got.offset <= *start,
                        "recent={recent}: line at {start} (ts {t:?}) is inside the window \
                         but the scan starts at {}",
                        got.offset
                    );
                }
            }
            assert!(
                starts.contains(&got.offset),
                "offset {} is not a line start",
                got.offset
            );
            assert!(
                got.offset > starts[2_000],
                "recent={recent}: the old prefix was not skipped: starts at {}",
                got.offset
            );
        }
    }

    /// The cost is the window, not the file: a long old head is never read.
    #[test]
    fn reads_are_bounded_by_the_window_not_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut ts: Vec<Option<i64>> = (0..160_000).map(|i| Some(i / 10)).collect();
        ts.extend((0..50).map(|i| Some(1_000_000 + i)));
        let (path, _) = write(&dir, &ts);
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > 8 * 1024 * 1024, "fixture too small: {size}");
        let got = window_start(&path, 900_000, &ts_of).unwrap();
        assert!(
            got.bytes_read < 1024 * 1024,
            "read {} of {size} bytes for a 50-line window",
            got.bytes_read
        );
        assert!(got.offset > size - 1024 * 1024, "offset {}", got.offset);
    }

    /// Runs of 5.8 MB of old records after newer ones exist in real
    /// transcripts. What was written before such a run is still in the window.
    #[test]
    fn a_long_run_of_old_records_does_not_hide_what_came_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut ts: Vec<Option<i64>> = (0..100_000).map(|_| Some(1)).collect();
        ts.extend((0..5_000).map(|_| Some(1_000_000)));
        ts.extend((0..100_000).map(|_| Some(2)));
        ts.push(Some(1_000_001));
        let (path, starts) = write(&dir, &ts);
        let run = starts[205_000] - starts[105_000];
        assert!(run > 5 * 1024 * 1024, "fixture too small: {run}");
        let got = window_start(&path, 900_000, &ts_of).unwrap();
        assert!(got.offset <= starts[100_000], "{} skips it", got.offset);
        assert!(got.offset > 0, "the old head is still not read");
    }

    /// Nothing to go on is not a reason to skip anything.
    #[test]
    fn a_file_with_no_readable_timestamps_is_read_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write(&dir, &vec![None; 5_000]);
        assert_eq!(window_start(&path, 10, &ts_of).unwrap().offset, 0);
        let empty = dir.path().join("e.jsonl");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(window_start(&empty, 10, &ts_of).unwrap().offset, 0);
    }

    /// A file wholly inside the window starts at 0; a record longer than a
    /// read chunk, and a torn final line, must not confuse the line boundary.
    #[test]
    fn long_records_and_a_torn_tail_keep_the_offset_on_a_line_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!(
                "{{\"ts\":{i},\"pad\":\"{}\"}}\n",
                "y".repeat(100_000)
            ));
        }
        let recent = body.len();
        body.push_str("{\"ts\":5000,\"pad\":\"z\"}\n{\"ts\":50");
        let path = dir.path().join("l.jsonl");
        std::fs::write(&path, &body).unwrap();
        let got = window_start(&path, 4_000, &ts_of).unwrap();
        assert!(got.offset as usize <= recent, "skipped the recent record");
        assert!(got.offset > 0, "did not skip a 4 MB old head");
        assert!(
            got.offset == 0 || body.as_bytes()[got.offset as usize - 1] == b'\n',
            "offset {} is mid-line",
            got.offset
        );
        let all_new = window_start(&path, 0, &ts_of).unwrap();
        assert_eq!(all_new.offset, 0);
    }
}
