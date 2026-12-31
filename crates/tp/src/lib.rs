//! The `fl` command set as a library, so both binaries can share it: `fl` parses
//! a command line into one of these commands, and `fld` can run the same code
//! the stdio MCP server (`mcp`) does.

use anyhow::{Context, Result};
use std::path::PathBuf;

pub mod cmd;
pub mod mcp;
pub mod mcp_http;
pub mod query_log;
pub mod secrets;

pub use cmd::index::*;
pub use cmd::mcp_http::*;
pub use cmd::net::*;
pub use cmd::reach::*;
pub use cmd::read::*;

/// A point in time, written the way a person would. A relative bound alone
/// cannot express a specific past day, and a quiet day would silently return
/// an earlier busy day's turns. Accepted, in order of specificity:
///   `2026-08-04`         → local midnight that day
///   `2026-08-04T14:30`   → local wall-clock
///   `1786437984823`      → unix ms, for machine paging
///   `4h` / `2d`          → that long before `now`
pub fn parse_time_bound(s: &str, now_ms: tp_core::Millis) -> Result<i64> {
    let s = s.trim();
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return local_ms(d.and_hms_opt(0, 0, 0).unwrap(), s);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return local_ms(dt, s);
        }
    }
    // Unix ms: only a bare integer this large is unambiguous against `4h`.
    if s.len() >= 10 && s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().with_context(|| format!("bad timestamp {s:?}"));
    }
    Ok(now_ms
        .saturating_sub_ms(parse_duration(s)?.as_millis() as i64)
        .get())
}

/// Interpreted in the machine's zone, matching how `fmt_ts` prints timestamps:
/// a date typed after reading local-time output must mean the same day.
fn local_ms(dt: chrono::NaiveDateTime, orig: &str) -> Result<i64> {
    use chrono::TimeZone;
    match chrono::Local.from_local_datetime(&dt).earliest() {
        Some(t) => Ok(t.timestamp_millis()),
        // A DST spring-forward gap has no such local time. Saying so beats
        // silently shifting the window by an hour.
        None => anyhow::bail!("{orig:?} does not exist in this timezone (DST gap)"),
    }
}

/// An exclusive lock on `path`, held until the file is dropped or the process
/// ends. `wait` bounds how long to wait for another holder; `None` waits.
pub fn lock_file(
    path: &std::path::Path,
    wait: Option<std::time::Duration>,
) -> Result<std::fs::File> {
    use anyhow::Context as _;
    use std::os::fd::AsRawFd as _;
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let started = std::time::Instant::now();
    loop {
        // SAFETY: the descriptor is open for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        anyhow::ensure!(
            wait.is_none_or(|w| started.elapsed() < w),
            "{} is held by another process",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `App::addressability`, with the HTTP clients it cannot see: their names are
/// in this crate's setting, and one that is not there is nobody.
pub fn addressability(app: &tp_app::App, target: &str) -> Result<tp_core::Addressability> {
    let known = app.addressability(target)?;
    let client = target
        .strip_prefix(app.machine_id())
        .and_then(|t| t.strip_prefix("/http/"));
    Ok(match client {
        Some(name) if !mcp_http::Config::load()?.is_some_and(|c| c.client(name).is_some()) => {
            tp_core::Addressability::Unknown {
                transcript_readable: false,
            }
        }
        _ => known,
    })
}

/// Accepts `5s`, `30m`, `6h`, `3d`, `2w`. A bare number is hours, the useful
/// default for a search window.
pub fn parse_duration(s: &str) -> Result<std::time::Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_alphabetic()).unwrap_or(s.len()));
    let n: u64 = num.parse().with_context(|| format!("bad duration {s:?}"))?;
    // Checked, and overflow is an error rather than a clamp: release builds
    // wrap silently and would hand back an arbitrary window, and a caller
    // that typed a nonsense duration wants to be told, not quietly given a
    // different question's results.
    let mul = |per: u64| {
        n.checked_mul(per)
            .with_context(|| format!("duration {s:?} is too large"))
    };
    let secs = match unit {
        "s" => n,
        "m" => mul(60)?,
        "h" | "" => mul(3600)?,
        "d" => mul(86400)?,
        "w" => mul(604800)?,
        other => anyhow::bail!("unknown duration unit {other:?} (use s/m/h/d/w)"),
    };
    Ok(std::time::Duration::from_secs(secs))
}

#[cfg(test)]
mod duration_tests {
    /// Release builds ship with overflow checks off, so an unchecked multiply
    /// would wrap silently there and panic in debug; it must be an error in both.
    #[test]
    fn a_duration_too_large_to_represent_is_refused_not_wrapped() {
        for s in [
            "999999999999999999w",
            "999999999999999999d",
            "18446744073709551615m",
        ] {
            let err = parse_duration(s).unwrap_err().to_string();
            assert!(err.contains("too large"), "{s}: {err}");
        }
    }

    /// The guard must not refuse any window a person could mean.
    #[test]
    fn ordinary_durations_still_parse() {
        assert_eq!(parse_duration("30s").unwrap().as_secs(), 30);
        assert_eq!(parse_duration("4h").unwrap().as_secs(), 4 * 3600);
        assert_eq!(
            parse_duration("100000d").unwrap().as_secs(),
            100_000 * 86400
        );
    }

    use super::parse_duration;

    #[test]
    fn units() {
        assert_eq!(parse_duration("5s").unwrap().as_secs(), 5);
        assert_eq!(parse_duration("30m").unwrap().as_secs(), 1800);
        assert_eq!(parse_duration("6h").unwrap().as_secs(), 21600);
        assert_eq!(parse_duration("3d").unwrap().as_secs(), 259200);
        assert_eq!(parse_duration("2w").unwrap().as_secs(), 1209600);
        assert_eq!(
            parse_duration("6").unwrap().as_secs(),
            21600,
            "bare number is hours"
        );
        assert!(parse_duration("5y").is_err());
        assert!(parse_duration("abc").is_err());
    }
}

pub fn db_path() -> PathBuf {
    tp_db::default_db_path()
}

/// An owned `Retrieval` for `fl mcp`. Assembly lives in tp-app; this only
/// supplies this binary's identity.
pub fn retrieval() -> Result<tp_search::Retrieval> {
    Ok(tp_app::build_retrieval(&machine_id()?))
}

pub fn app() -> Result<tp_app::App> {
    tp_app::App::open(&db_path(), &tp_net::identity::default_key_path())
}

/// The session id to read for an address. `floo_live` hands out conversation
/// addresses (`…/conv-<uuid>`) as the stable way to name a session, so a read
/// must accept one: it reads the segment the conversation answers on now. A
/// session id is returned unchanged, and reading it stays literal, because a
/// caller naming an old segment means that segment.
pub fn segment_to_read(address: &str) -> Result<String> {
    if !tp_reach::is_conversation_address(address) {
        return Ok(address.to_string());
    }
    app()?.current_segment(address)?.ok_or_else(|| {
        anyhow::anyhow!(
            "{address} is a conversation address with no transcript segment on this \
             machine — pass a session id from floo_sessions instead"
        )
    })
}

/// This machine's id — the address prefix every `session.id` carries, and the
/// device identity peers verify signatures against. Deliberately one value,
/// and the key fingerprint rather than a random id: a peer that verifies a
/// signature has thereby verified the id, and a human comparing fingerprints
/// out of band is comparing something load-bearing. Safe as a `SessionId`
/// segment: base32 plus `-` grouping never contains `/`.
pub fn machine_id() -> Result<String> {
    Ok(identity()?.device_id)
}

pub fn identity() -> Result<tp_net::Identity> {
    tp_net::Identity::load_or_create(&tp_net::identity::default_key_path())
        .context("load or create device identity")
}

pub fn hostname() -> String {
    tp_net::identity::hostname()
}

/// Render a stored timestamp (unix ms) in the local timezone.
/// `from_timestamp_millis` yields UTC, which formatted without a marker is
/// indistinguishable from local time. Local without a marker is deliberate,
/// matching `ls -l`: the timestamps are cross-referenced against the user's
/// own clock, and a zone suffix on every row is noise.
pub fn fmt_ts(ts: Option<tp_core::Millis>) -> String {
    match ts {
        Some(ms) => chrono::DateTime::from_timestamp_millis(ms.get())
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| "-".to_string()),
        None => "-".to_string(),
    }
}

#[cfg(test)]
mod time_bound_tests {
    use super::parse_time_bound;

    const NOW: tp_core::Millis = tp_core::Millis::new(1_786_437_984_823);

    #[test]
    fn duration_is_relative_to_now() {
        assert_eq!(
            parse_time_bound("4h", NOW).unwrap(),
            NOW.get() - 4 * 3_600_000
        );
        assert_eq!(
            parse_time_bound("2d", NOW).unwrap(),
            NOW.get() - 2 * 86_400_000
        );
    }

    /// A bare date means local midnight, the zone the timestamps are printed
    /// in: a date typed after reading the output selects the day the reader saw.
    #[test]
    fn a_date_is_local_midnight() {
        use chrono::TimeZone;
        let got = parse_time_bound("2026-08-04", NOW).unwrap();
        let want = chrono::Local
            .with_ymd_and_hms(2026, 8, 4, 0, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(got, want);
    }

    /// A day is a range: without an upper bound a quiet day returns an earlier
    /// busy day's turns and looks like an answer.
    #[test]
    fn a_day_is_a_bounded_range() {
        let start = parse_time_bound("2026-08-04", NOW).unwrap();
        let end = parse_time_bound("2026-08-05", NOW).unwrap();
        assert_eq!(end - start, 86_400_000, "one day apart");
        assert!(start < end);
    }

    #[test]
    fn wall_clock_and_epoch_ms_both_parse() {
        let day = parse_time_bound("2026-08-04", NOW).unwrap();
        let noon = parse_time_bound("2026-08-04T12:00", NOW).unwrap();
        assert_eq!(noon - day, 12 * 3_600_000);
        assert_eq!(parse_time_bound("1786437984823", NOW).unwrap(), NOW.get());
    }

    /// The digit-length rule is what keeps a duration from being read as an
    /// epoch.
    #[test]
    fn short_digits_are_not_mistaken_for_epoch_ms() {
        // "6" with no unit is hours, not 6ms.
        assert_eq!(
            parse_time_bound("6", NOW).unwrap(),
            NOW.get() - 6 * 3_600_000
        );
    }

    #[test]
    fn garbage_is_an_error_not_a_silent_default() {
        assert!(parse_time_bound("last tuesday", NOW).is_err());
        assert!(parse_time_bound("2026-13-99", NOW).is_err());
    }
}

#[cfg(test)]
mod fmt_ts_tests {
    use super::fmt_ts;

    /// Rendering follows the machine's clock, not UTC. The expectation is
    /// computed locally rather than hardcoded so this holds in any zone,
    /// including a UTC runner where the two coincide.
    #[test]
    fn renders_in_local_time_not_utc() {
        let ms = 1_786_150_093_693i64;
        let expected = chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(fmt_ts(Some(tp_core::Millis::new(ms))), expected);

        // On a machine offset from UTC the two must differ, or the test would
        // pass against a UTC renderer too.
        let utc = chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let offset_secs = chrono::Local::now().offset().local_minus_utc();
        if offset_secs != 0 {
            assert_ne!(
                fmt_ts(Some(tp_core::Millis::new(ms))),
                utc,
                "off-UTC machine must not render UTC"
            );
        }
    }

    #[test]
    fn missing_timestamp_is_a_dash() {
        assert_eq!(fmt_ts(None), "-");
    }
}
