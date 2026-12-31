#![allow(clippy::print_stdout)]
//! Exempt from the workspace `print_stdout` lint for one line: `--version`
//! answers on stdout because a caller pipes it. `print_stderr` is not exempt:
//! every diagnostic goes through `tp_core::logging`, so it carries a timestamp,
//! which a daemon log needs most.

//! `fld` — the resident daemon. Three jobs, one process: serve the peer HTTP API
//! (`tp-net::server`), keep `live_session` honest via the discovery scan, and
//! keep the session index current (bounded, hourly).
//!
//! TCC-free by design: it binds a socket, reads `~/.claude`, runs `ps`/`lsof`
//! and writes SQLite — all of which a bare LaunchAgent can do without prompts.
//! Injection needs Automation and lives in `tp`, which a human runs from a GUI
//! session that can hold the grant (see `tp_reach::discover::scan_all`).
//!
//! A separate binary rather than `fl serve` because it is a different kind of
//! program: `tp` is stateless and exits; `fld` is a supervised long-lived
//! service whose lifecycle launchd owns.

use anyhow::{Context, Result};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<()> {
    // Answered before the bind: asking a supervised daemon its version must
    // work while a copy of it is already running, which is when it gets asked.
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("fld {}", tp_core::VERSION_LINE);
        return Ok(());
    }

    // Installed first: until a handler exists, SIGTERM's default disposition
    // kills the process, and launchd can stop the daemon at any point of its
    // startup. `ctrl_c()` installs lazily, on first poll, so SIGINT gets an
    // explicit stream too.
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    let mut int = signal(SignalKind::interrupt()).context("install SIGINT handler")?;

    // Before anything that can log: `tp` and `fld` share a stderr convention
    // and, under launchd, a file, so the service field is what tells them apart.
    tp_core::exit_quietly_on_broken_pipe();
    tp_core::logging::set_service("tpd");
    // launchd's stderr file, bounded before `to_file`: a daemon that cannot
    // start writes its error here and is restarted forever, so the file grows
    // exactly while nothing is running to rotate it.
    tp_core::logging::bound_foreign_log(
        &tp_db::teleport_dir().join("tpd.err.log"),
        tp_core::logging::MAX_BYTES,
    );
    // The daemon writes its own log so it can rotate it. launchd's stderr file
    // stays as the capture for panics and anything before this line.
    let log_path = tp_db::teleport_dir().join("tpd.log");
    if let Err(e) = tp_core::logging::to_file(&log_path) {
        // Stderr is still the fallback inside `emit`, so this degrades to
        // launchd's capture rather than to silence.
        tp_core::log_warn!(
            "cannot write {}: {e:#} — logging to stderr",
            log_path.display()
        );
    }

    // Held until the process ends. One daemon per store: a second one would
    // scan, index and wake beside the first, and record itself as the one
    // running. Waited for briefly, because a restart starts the new process
    // while the old one is still leaving.
    let _only = fl::lock_file(
        &tp_db::teleport_dir().join("fld.lock"),
        Some(std::time::Duration::from_secs(5)),
    )
    .context("another fld is already running on this store — not starting a second one")?;

    let identity = tp_net::Identity::load_or_create(&tp_net::identity::default_key_path())
        .context("load device identity")?;
    let name = tp_net::identity::hostname();

    tp_core::log_info!(
        "tpd {} — {} ({})",
        tp_core::VERSION_LINE,
        name,
        identity.device_id
    );

    // Provider::Scan: a scan reads the transcripts themselves, so a peer's
    // answer never depends on anything having been copied into this database.
    let app = tp_app::App::open(
        &tp_db::default_db_path(),
        &tp_net::identity::default_key_path(),
    )
    .context("open app")?;
    app.ensure_self_machine()?;

    let machine_id = app.machine_id().to_string();

    // Read once, before `app` moves into the server state, so every line below
    // agrees on one answer.
    let listen = app.peer_listen().context("read peer-listen setting")?;
    let port = listen.port;

    let state = tp_serve::state_from(app);

    // The local adapter, over the same `App` the peer server holds. A separate
    // listener because the audiences differ: a trusted peer over TLS with a
    // signature, and this machine's panel over a mode-0600 socket.
    //
    // A failure here does not stop the daemon: the two are independent failure
    // domains, and giving up would also cost the discovery scan, delivery and
    // every peer read. The error is logged with the path so it is findable.
    let sock = tp_db::daemon_socket_path();
    match tp_serve::local::bind(&sock) {
        Ok(listener) => {
            tp_core::log_info!("local api on {}", sock.display());
            let app_for_local = state.app.clone();
            tokio::spawn(tp_serve::local::serve(listener, app_for_local));
        }
        Err(e) => tp_core::log_warn!(
            "local api unavailable ({}): {e} — the panel will fall back to reading the database",
            sock.display()
        ),
    }

    // 0.0.0.0: peers are by definition not on loopback. Every non-loopback
    // request still has to carry a valid signature from a trusted peer.
    if listen.enabled {
        let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        // Its own failure domain, like the two around it: a port another
        // program holds must not cost the mailbox, the scan and the wakes.
        match tp_serve::serve(state, addr).await {
            Ok(bound) => {
                tp_serve::local::set_serving_port(bound.port());
                tp_core::log_info!("serving on {bound}");
            }
            Err(e) => tp_core::log_warn!(
                "peer port {port} could not be opened: {e:#} — no other machine can reach this \
                 one. Choose another with `fl listen on --port N`, then restart fld."
            ),
        }
    } else {
        // Said, not silent: someone who expects to be reachable must learn it
        // from the log rather than from a pairing that never completes.
        tp_core::log_info!(
            "peer port CLOSED — this machine is not reachable from another. Turn \
             it on in the panel, or with `fl listen on`. Everything local — the \
             mailbox, waking a session, search — is unaffected."
        );
    }
    // The MCP-over-HTTP listener, only when `fl mcp-http on` was run. Its own
    // failure domain, like the local adapter: a taken port is logged and the
    // daemon carries on. The machine id is read before `app` moved.
    fl::mcp_http::start_if_enabled(&machine_id);

    // Publish what is running. Only the holder of the lock gets here.
    //
    // A fresh handle: `app` moved into `state_from` above.
    tp_db::Db::open(&tp_db::default_db_path())?
        .record_daemon_start(tp_core::VERSION_LINE, std::process::id())?;
    // A stale override makes a freshly installed daemon run old parsing rules
    // while reporting a new version, so it is named at startup.
    for o in tp_ingest::adapter::descriptor_overrides() {
        if !o.identical {
            tp_core::log_warn!(
                "descriptor override {} differs from the embedded {} — customized or stale; `fl version` explains",
                o.path.display(),
                o.id
            );
        }
    }

    // No transcript watcher. A transcript is read where it lies, by the scan
    // provider, on the query that asks for it: no second writer racing this
    // daemon, no checkpoint to go stale, no copy of the corpus. The cost is
    // history a runtime has since deleted. `fl ingest` still writes, for
    // runtimes that keep no transcript of their own.

    // Its own `App` rather than a share of the server's: this thread writes on
    // every cycle, and behind the server's mutex it would park ping and pairing
    // behind a process scan. A separate `App` is a separate WAL connection.
    let scan_app = tp_app::App::open(
        &tp_db::default_db_path(),
        &tp_net::identity::default_key_path(),
    )
    .context("open app for discovery scan")?;
    std::thread::spawn(move || run_discovery_scan(scan_app));

    // Same reasoning, a third connection: indexing parses transcripts and
    // writes per file, which must not queue behind (or in front of) either.
    let index_app = tp_app::App::open(
        &tp_db::default_db_path(),
        &tp_net::identity::default_key_path(),
    )
    .context("open app for session indexing")?;
    std::thread::spawn(move || run_session_index(index_app));

    // A fourth, for wakes whose target was busy when they were first tried: one
    // can take seconds, and nothing else may wait behind it.
    let wake_app = tp_app::App::open(
        &tp_db::default_db_path(),
        &tp_net::identity::default_key_path(),
    )
    .context("open app for held wakes")?;
    std::thread::spawn(move || run_held_wakes(wake_app));

    // Serve until stopped, and stop by RETURNING rather than by dying.
    //
    // The plist asks for a restart only on an unclean exit, so a clean return
    // is what makes `launchctl bootout` final instead of the first half of a
    // respawn loop. A process terminated by a signal is not a clean exit.
    //
    // Both signals, because the two ways this daemon is stopped send different
    // ones: a developer in a terminal sends SIGINT, launchd sends SIGTERM.
    // SIGTERM at its default disposition does end the process, which is why
    // this looked like it worked.
    let signal = tokio::select! {
        _ = int.recv() => "SIGINT",
        _ = term.recv() => "SIGTERM",
    };
    tp_core::log_info!("shutting down ({signal})");
    if let Err(e) = tp_db::Db::open(&tp_db::default_db_path()).and_then(|db| db.checkpoint()) {
        tp_core::log_warn!("the database log was not folded in: {e:#}");
    }
    Ok(())
}

/// Tries held wakes again on a machine where no panel does (only for panes the
/// daemon may type into; see `tp_app::wake_relay`), and repeats wakes that came
/// to nothing on every machine.
fn run_held_wakes(app: tp_app::App) {
    use fl::DaemonWake;
    use tp_reach::DeliveryOutcome::{Held, NoMessages, Woke};
    // One handed to a panel that cannot do it either stays due; this keeps it
    // from being handed over again every few seconds.
    let mut tried: std::collections::HashMap<String, std::time::Instant> = Default::default();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(5));
        let mut due = tp_app::wake_relay::take_without_panel();
        tried.retain(|_, at| at.elapsed().as_secs() < 600);
        match app.wakes_to_repeat() {
            Ok(repeat) => due.extend(
                repeat
                    .into_iter()
                    .filter(|s| tried.insert(s.clone(), std::time::Instant::now()).is_none()),
            ),
            Err(e) => tp_core::log_warn!("could not look for unanswered wakes: {e:#}"),
        }
        for session in due {
            let DaemonWake::Tried(outcome, _) = fl::wake_from_daemon(&app, &session) else {
                continue;
            };
            match outcome {
                Held(..) => {}
                Woke(_) => tp_core::log_info!("held wake of {session} done"),
                NoMessages => tp_core::log_info!("held wake of {session}: already read"),
                other => tp_core::log_warn!("held wake of {session} not done: {other:?}"),
            }
        }
    }
}

/// Active-scan discovery: authoritative for `live_session` liveness every
/// `SCAN_INTERVAL_SECS` — adds what hook registration missed, prunes what it
/// never cleaned up. A failed cycle is logged and the loop continues; one
/// transient `lsof`/`osascript` hiccup must not take the daemon down.
fn run_discovery_scan(app: tp_app::App) {
    // Read once at startup: descriptors change when a user edits
    // ~/.teleport/runtimes.d and restarts, the same lifecycle as the roots.
    let signatures = tp_reach::discover::signatures(tp_ingest::adapter::process_signatures());
    if signatures.is_empty() {
        tp_core::log_warn!("no harness declares a process signature — scan discovery is inert");
    }

    // Sessions already read and found to be real conversations. The sweep below
    // runs every cycle, and this is what makes that affordable: a `locate` plus
    // a first-line read is paid once per session, not once per session per
    // interval. Deliberately not persisted — a fresh daemon re-reads everything
    // once, which costs one cycle and removes any chance of a stale verdict
    // outliving the file it was formed from.
    //
    // Only definite verdicts land here. "Cannot tell" is the state every
    // session passes through before its transcript's first line is written, and
    // caching it would make the sweep permanently blind to the newest rows.
    let mut judged: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Consecutive cycles that found nothing. Reset on any non-empty scan.
    let mut empty_cycles = 0u32;

    loop {
        // Scan first, then sleep, so a restart does not leave `live_session`
        // stale for a full interval before the first reconcile.
        // Declared sessions expire on their own heartbeat, not on the scan —
        // two halves of one job sharing a cycle. A failure in either half
        // must not skip the other.
        match app.sweep_declared() {
            Ok((marked, evicted)) if marked > 0 || evicted > 0 => {
                tp_core::log_info!("presence sweep marked {marked} stale, evicted {evicted}");
            }
            Ok(_) => {}
            Err(e) => tp_core::log_warn!("presence sweep failed (will retry): {e:#}"),
        }

        // Claude Code spawns headless `-p` sub-conversations inside a live pane;
        // each registers like a conversation, and a hook row is removed only by
        // the SessionEnd of the process that made it. A sub-call KILLED rather
        // than exited never fires one — verified by experiment: three spawned
        // and signalled, three rows left behind, none unregistered — and the
        // row then carries the pane's pid, so reconcile refreshes it for as long
        // as the pane lives and staleness never evicts it.
        //
        // Per cycle rather than once at startup, which is what this used to be.
        // The cost that bought "startup only" was a `locate` plus a file read
        // per hook row per interval, forever; `judged` pays it once per session
        // instead, which leaves only rows the sweep has never seen — a handful
        // a day, the figure the original reasoning assumed. What that buys is
        // the difference between "clean after a restart" and "clean within a
        // minute", and one interrupted pipeline run is what showed the gap:
        // 54 rows on one pane, a restart away from going.
        match app.sweep_non_conversations(&mut judged) {
            Ok(0) => {}
            Ok(n) => tp_core::log_info!(
                "swept {n} registration(s) that were not conversations \
                 (headless sub-conversations whose pane is still running)"
            ),
            // Never fatal: an unreadable transcript must not cost the cycle its
            // other half, nor the daemon its life.
            Err(e) => tp_core::log_warn!("non-conversation sweep failed (will retry): {e:#}"),
        }

        let found = tp_reach::scan_all(&signatures);
        // An empty scan is only believed on the second consecutive cycle: the
        // scan's inputs (`ps`, tmux, osascript) all degrade silently to empty,
        // so one empty result cannot be told from "could not look", and acting
        // on it deletes every scan-tracked session. One cycle of delay is free;
        // the sessions stay addressable throughout. Same grace-then-act shape
        // as `sweep_declared`.
        if found.is_empty() {
            empty_cycles += 1;
        } else {
            empty_cycles = 0;
        }
        let empty = if empty_cycles >= 2 {
            tp_reach::discover::EmptyScan::Authoritative
        } else {
            if empty_cycles == 1 {
                tp_core::log_info!(
                    "scan found nothing — not pruning yet (a failed `ps`/tmux/osascript looks \
                     identical to an idle machine; confirming on the next cycle)"
                );
            }
            tp_reach::discover::EmptyScan::Unverified
        };
        if let Err(e) = app.reconcile_scan(&found, empty) {
            tp_core::log_warn!("discovery scan cycle failed (will retry): {e:#}");
        }
        std::thread::sleep(std::time::Duration::from_secs(tp_reach::SCAN_INTERVAL_SECS));
    }
}

/// How often the session index is refreshed. An hour keeps `fl sessions
/// --topic` within the hour of reality without a watcher: a new or grown
/// transcript is picked up by `index::run` comparing (mtime, size), so a cycle
/// with nothing new costs a directory walk.
const INDEX_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Files parsed per cycle. Bounded so a large backlog (the first pass over a
/// corpus is hundreds of thousands of files) is absorbed over many cycles
/// rather than holding a write connection for as long as it takes, and so no
/// cycle runs long. Unchanged files do not count against it.
const INDEX_FILES_PER_CYCLE: usize = 2000;

/// Pause between cycles while a backlog remains. A cycle that parsed a full
/// `INDEX_FILES_PER_CYCLE` stopped at the limit, not at the end, and waiting an
/// hour each time would spread a first install (or a migration that resets the
/// scan positions) over days. The pause lets mailbox writes and hooks in
/// between the per-file transactions.
const BACKLOG_PAUSE: std::time::Duration = std::time::Duration::from_secs(5);

/// The wait before the next cycle, from how many files this one parsed (`None`
/// when it failed: retry on the normal cadence, not in a tight loop).
fn next_index_delay(files_parsed: Option<usize>) -> std::time::Duration {
    match files_parsed {
        Some(n) if n >= INDEX_FILES_PER_CYCLE => BACKLOG_PAUSE,
        _ => INDEX_INTERVAL,
    }
}

/// Wait before the first cycle, so daemon startup (bind, registration, the
/// discovery scan's first pass) is not competing with a corpus walk.
const INDEX_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// How often to stat every indexed session's source to flip
/// `content_available` when a runtime has deleted a transcript. It walks every
/// row, so once a day: deletion happens on a days-to-weeks scale.
const MISSING_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

const _: () = assert!(
    MISSING_CHECK_INTERVAL.as_secs() > INDEX_INTERVAL.as_secs() && INDEX_FILES_PER_CYCLE > 0,
    "the missing-source check must be rarer than the cycle, and a cycle must parse something"
);

/// Whether this cycle should also check for vanished sources: the first cycle
/// after start, then once `MISSING_CHECK_INTERVAL` after the last check.
fn missing_check_due(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    interval: std::time::Duration,
) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= interval)
}

/// How often to merge the FTS5 segments. Every pass that replaces a session's
/// turns deletes rows from `turn_fts` and `session_fts`, and a delete only adds
/// a tombstone: 1.4 GB of dead segments piled up in `session_fts` before anyone
/// ran `optimize`. Once a day keeps that bounded without paying for it hourly.
///
/// The merge runs in short steps, each releasing the write lock, so a mailbox
/// write or a hook gets in between them; it is still work, hence rare, and in
/// the index thread rather than a request path. VACUUM is never run here: it
/// needs twice the disk, which is not this daemon's call to make.
const OPTIMIZE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Whether this cycle should also merge the FTS5 segments: on the same cadence
/// as `missing_check_due`, and only after a cycle that did not error, so a
/// failing index does not add a long lock to a bad day.
fn optimize_due(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    interval: std::time::Duration,
    cycle_ok: bool,
) -> bool {
    cycle_ok && missing_check_due(last, now, interval)
}

/// Keeps the session index current. Never fatal: a failed cycle is logged and
/// the next one runs; the index is a convenience that `fl index` can repair.
fn run_session_index(app: tp_app::App) {
    std::thread::sleep(INDEX_FIRST_DELAY);
    let mut last_missing_check: Option<std::time::Instant> = None;
    let mut last_optimize: Option<std::time::Instant> = None;
    loop {
        let now = std::time::Instant::now();
        let check_missing = missing_check_due(last_missing_check, now, MISSING_CHECK_INTERVAL);
        let opts = tp_app::index::IndexOptions {
            limit: Some(INDEX_FILES_PER_CYCLE),
            runtime: None,
            check_missing,
        };
        let result = app.index_sessions(&opts);
        let cycle_ok = result.is_ok();
        let delay = next_index_delay(result.as_ref().ok().map(|s| s.files_parsed));
        match result {
            Ok(stats) => {
                if check_missing {
                    last_missing_check = Some(now);
                }
                if stats.files_parsed > 0 || stats.content_missing > 0 {
                    tp_core::log_info!(
                        "index: parsed {} file(s) into {} session(s), {} turn(s); {} source(s) gone",
                        stats.files_parsed,
                        stats.sessions,
                        stats.turns,
                        stats.content_missing
                    );
                }
            }
            Err(e) => tp_core::log_warn!("index cycle failed (will retry): {e:#}"),
        }
        if optimize_due(last_optimize, now, OPTIMIZE_INTERVAL, cycle_ok) {
            // Marked tried either way: a failure retried every hour would do
            // the work hourly instead of daily.
            last_optimize = Some(now);
            match app.optimize_index() {
                Ok(()) => tp_core::log_info!("index: merged the FTS segments"),
                Err(e) => tp_core::log_warn!("index optimize failed (next try tomorrow): {e:#}"),
            }
            // Daily too, and nothing to do with the index: images sent with
            // messages are kept `attachments::KEEP` and then removed.
            match tp_app::attachments::prune() {
                Ok(0) => {}
                Ok(n) => tp_core::log_info!("removed {n} expired message attachment folder(s)"),
                Err(e) => {
                    tp_core::log_warn!("attachment cleanup failed (next try tomorrow): {e:#}")
                }
            }
        }
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn the_missing_check_runs_first_then_once_per_interval() {
        let day = Duration::from_secs(24 * 3600);
        let t0 = Instant::now();
        assert!(missing_check_due(None, t0, day), "first cycle checks");
        assert!(!missing_check_due(
            Some(t0),
            t0 + Duration::from_secs(3600),
            day
        ));
        assert!(!missing_check_due(
            Some(t0),
            t0 + day - Duration::from_secs(1),
            day
        ));
        assert!(missing_check_due(Some(t0), t0 + day, day));
    }

    #[test]
    fn a_full_cycle_means_a_backlog_and_the_next_one_follows_at_once() {
        assert_eq!(next_index_delay(Some(INDEX_FILES_PER_CYCLE)), BACKLOG_PAUSE);
        assert_eq!(
            next_index_delay(Some(INDEX_FILES_PER_CYCLE - 1)),
            INDEX_INTERVAL
        );
        assert_eq!(next_index_delay(Some(0)), INDEX_INTERVAL);
        assert_eq!(next_index_delay(None), INDEX_INTERVAL, "a failed cycle");
    }

    #[test]
    fn fts_segments_are_merged_once_a_day_and_only_after_a_clean_cycle() {
        let day = Duration::from_secs(24 * 3600);
        let t0 = Instant::now();
        assert!(optimize_due(None, t0, day, true), "first clean cycle");
        assert!(!optimize_due(None, t0, day, false), "a failed cycle waits");
        assert!(!optimize_due(
            Some(t0),
            t0 + Duration::from_secs(3600),
            day,
            true
        ));
        assert!(!optimize_due(Some(t0), t0 + day, day, false));
        assert!(optimize_due(Some(t0), t0 + day, day, true));
    }
}
