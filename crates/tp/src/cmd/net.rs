#![allow(clippy::print_stdout, clippy::print_stderr)]
//! Exempt from the workspace print lints: this module's output is the product.
//! See [workspace.lints.clippy] in the root Cargo.toml for why the lint exists
//! everywhere else.

//! Network and identity commands: id, live, peers, discover, version, pairing.

use crate::{app, db_path, hostname, identity};
use anyhow::Result;

pub fn run_id() -> Result<()> {
    let id = identity()?;
    println!("device id : {}", id.device_id);
    println!("name      : {}", hostname());
    println!("port      : {}", app()?.peer_listen()?.port);
    println!("\nCompare the device id out of band before approving on either side.");
    Ok(())
}

pub fn run_live() -> Result<()> {
    let rows = app()?.live_detailed()?;

    if rows.is_empty() {
        println!("no live sessions known — either none are running, or `fld` hasn't completed its first scan cycle yet (every {}s)", tp_reach::SCAN_INTERVAL_SECS);
        return Ok(());
    }
    for row in &rows {
        // 'hook' rows carry a real session_id from the runtime; 'scan' rows are
        // inferred and may be a synthetic `scan-pid-N` placeholder.
        println!(
            "{:<6} pid {:<8} tty {:<12} last seen {}   [{}]",
            row.row.source,
            row.row.pid,
            row.row.tty.as_deref().unwrap_or("(none)"),
            crate::fmt_ts(Some(row.row.last_seen_at)),
            row.host.map_or("unknown", |h| h.as_str())
        );
        // Publish the conversation address when there is one: this listing is
        // where senders copy from, and a segment id stops being deliverable at
        // the target's next compaction. The segment id is still printed because
        // `fl turns` and stored messages are keyed by it.
        if row.address_is_stable() {
            println!(
                "       {}   (stable address — survives compaction)",
                row.address
            );
            println!("       {}   (current segment)", row.row.session_id);
        } else {
            println!("       {}", row.address);
        }
        // A synthetic address is deliverable and not readable, and without this
        // line it looks identical to a real one — an agent that reads "no turns"
        // from it goes looking for a plausible other id. The remedy is named
        // here because only the operator can apply it: a session registers once
        // at SessionStart with no heartbeat, so a recreated database loses it
        // until the session restarts.
        if row.address_is_synthetic() {
            println!(
                "       ^ scan-discovered, NOT registered: floonet does not know this session's \
                 real id, so it can be MESSAGED but not READ (`fl turns` finds nothing). It \
                 registers once at startup and never again — if floonet's database was recreated \
                 while it was running, that row is gone for good. Restart the session to restore it"
            );
        }
        // Said before anyone picks this row: a background session cannot be
        // woken, and three identical-looking rows for one folder is how a
        // sender expected a wake that never came and an agent killed the
        // owner's own terminal instead of the session it was asked to stop.
        if row.host == Some(tp_reach::discover::Host::Background) {
            println!(
                "       ^ background session (agent view): it cannot be woken — no terminal \
                 to type into — so a message waits for its next inbox check"
            );
        }
        if row.has_conversation == Some(false) {
            println!(
                "       ^ no transcript on disk: a background job that never started, \
                 or one not yet given its first task — do not expect it to act"
            );
        }
        if let Some(cwd) = &row.row.cwd {
            println!("       {cwd}");
        }
    }
    println!("\n({} live session(s))", rows.len());
    Ok(())
}

pub fn run_peers() -> Result<()> {
    let peers = app()?.peers()?;
    if peers.is_empty() {
        println!(
            "no peers yet — `fl discover` to find them, `fl pair request <host:port>` to introduce"
        );
        return Ok(());
    }
    for p in &peers {
        println!(
            "{:<9} {:<24} {:<22} last seen {}",
            p.trust,
            p.name,
            p.addr.as_deref().unwrap_or("(no address)"),
            crate::fmt_ts(p.last_seen_at)
        );
        println!("          {}", p.id);
    }
    Ok(())
}

pub fn run_discover(host: &str) -> Result<()> {
    let app = app()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let found = rt.block_on(app.discover(host))?;

    for p in &found.peers {
        println!(
            "{:<22} {:<24} {}",
            p.addr,
            p.name,
            if p.known { "known" } else { "new" }
        );
        println!("          {}", p.device_id);
    }
    if found.peers.is_empty() {
        if found.answered > 0 {
            println!("{host} is this machine — nothing to pair with");
        } else {
            println!("no floonet daemon answered on {host}");
            println!(
                "(tried ports {}-{}; give an explicit host:port if it listens elsewhere)",
                tp_net::DEFAULT_PORT,
                tp_net::DEFAULT_PORT + tp_net::PROBE_PORTS - 1
            );
        }
    }
    Ok(())
}

/// Swap back to the binaries the last install replaced; `install.sh` keeps one
/// generation beside the live ones. Both or neither: `fl` and `fld` share a
/// database schema, and a daemon running a migration the CLI does not know is
/// worse than the failure being escaped.
pub fn run_rollback() -> Result<()> {
    // `"/"` on a missing HOME, like every other HOME read in the workspace: an
    // empty default would make the path relative to the cwd.
    let bin = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".to_string()))
        .join(".local")
        .join("bin");
    let pairs: Vec<_> = ["fl", "fld"]
        .iter()
        .map(|b| (bin.join(b), bin.join(format!(".{b}.prev"))))
        .collect();

    for (_live, prev) in &pairs {
        if !prev.exists() {
            anyhow::bail!(
                "no previous build to roll back to ({} is missing).\n\
                 install.sh keeps one generation, so this is what a FIRST install looks like —\n\
                 there is nothing behind it yet. To go back further, reinstall a release:\n\
                 \thttps://github.com/agentmessier-ai/floonet/releases",
                prev.display()
            );
        }
    }

    // Swap rather than overwrite, so a rollback is itself reversible: running
    // this twice returns to the starting point.
    for (live, prev) in &pairs {
        let scratch = live.with_extension("rollback-tmp");
        std::fs::rename(live, &scratch)?;
        std::fs::rename(prev, live)?;
        std::fs::rename(&scratch, prev)?;
        // When it was put in place, which is what `fl doctor` compares open
        // tool servers with, not when it was built.
        std::fs::File::options()
            .append(true)
            .open(live)?
            .set_modified(std::time::SystemTime::now())?;
    }

    // Not `VERSION_LINE`: that names the build being rolled away from. Ask the
    // binary now in place.
    let now = std::process::Command::new(&pairs[0].0)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "(could not read the restored binary's version)".to_string());
    println!("rolled back to {now}");
    println!("  (the build that was live is now the one `fl rollback` would restore)");

    // A LaunchAgent keeps running whatever it started with, which is the
    // version being rolled away from. `io.teleport.tpd` is a stable identifier
    // named by installed plists; do not rename it.
    println!();
    println!("The daemon is still running the old code. Restart it:");
    println!("  launchctl kickstart -k gui/$(id -u)/io.teleport.tpd");
    Ok(())
}

/// Both builds, and whether they agree. The binary on disk is not what serves
/// peer requests — a LaunchAgent keeps running whatever it started with — so
/// "did my upgrade take" is only answerable by comparing the two.
pub fn run_version() -> Result<()> {
    println!("fl   {}", tp_core::VERSION_LINE);

    // `?`, not `.ok()`: opening the database runs the migrations, and a
    // command whose job is "did my upgrade take" must not print success over a
    // failed schema upgrade. The `.ok()` on `daemon_status` is tolerant on
    // purpose: a missing row means the daemon has not started since the
    // feature shipped, which is what the message below says.
    let app = app()?;
    let daemon = app.daemon_status().ok().flatten();

    let Some(d) = daemon else {
        println!("fld  not recorded — the daemon has not started since this feature shipped");
        print_descriptor_overrides(&app);
        print_backup_age();
        return Ok(());
    };
    if !crate::cmd::read::daemon_is_live(d.pid) {
        println!(
            "fld  NOT running — the last one was {} (pid {})",
            d.version, d.pid
        );
        println!("  Start it:  launchctl kickstart -k gui/$(id -u)/io.teleport.tpd");
        print_descriptor_overrides(&app);
        print_backup_age();
        return Ok(());
    }
    println!(
        "fld  {}  · pid {} · up {}",
        d.version,
        d.pid,
        fmt_uptime((tp_core::now_ms() - d.started_at) / 1000)
    );

    match tp_core::compare_builds(&d.version, tp_core::VERSION_LINE) {
        tp_core::BuildMatch::Different => {
            println!(
                "\nThe daemon is running different code than this binary.\n\
                 Restart it:  launchctl kickstart -k gui/$(id -u)/io.teleport.tpd"
            );
        }
        // Not silence: saying nothing would read as "they match", which a
        // dirty tree cannot support.
        tp_core::BuildMatch::Unknown => {
            println!("\n(built from an uncommitted tree — the two cannot be compared)");
        }
        tp_core::BuildMatch::Same => {}
    }
    print_descriptor_overrides(&app);
    print_backup_age();
    Ok(())
}

/// How long since the last backup, and how much has no other copy. Here as
/// well as in `fl verify` because `fl version` is what a person runs without
/// being worried, which is when this is worth learning. Silent when nothing is
/// irreplaceable: transcripts still on disk can be re-read.
fn print_backup_age() {
    let Ok(app) = app() else {
        return;
    };
    let Ok((sessions, turns)) = app.irreplaceable() else {
        return;
    };
    if sessions == 0 {
        return;
    }

    match app.backup_status() {
        Ok(Some(b)) => {
            let days = (tp_core::now_ms() - b.taken_at) / 86_400_000;
            let when = match days {
                0 => "today".to_string(),
                1 => "yesterday".to_string(),
                d => format!("{d} days ago"),
            };
            // The turn delta is what makes the age actionable: the same age is
            // fine on an idle machine and alarming on a busy one.
            let now: i64 = app.turn_count().unwrap_or(b.turn_count);
            let drift = now - b.turn_count;
            println!(
                "\nbackup  {when} → {} ({} turn(s) since)",
                b.dest,
                if drift > 0 {
                    drift.to_string()
                } else {
                    "0".into()
                }
            );
        }
        // Never backed up is not "0 days ago"; it is the state a fresh install
        // stays in until someone acts.
        Ok(None) => {
            println!(
                "\nbackup  NEVER — {turns} turn(s) across {sessions} session(s) exist only here.\n\
                 \tfl backup ~/floonet-backup.db"
            );
        }
        Err(_) => {}
    }
}

/// Files in `~/.teleport/runtimes.d/` shadowing a built-in runtime. The binary
/// carries the shipped descriptors, so an override is either a customization
/// (it wins) or a stale copy from an older install. Content cannot tell the
/// two apart; naming the file and the difference is the whole job.
pub fn print_descriptor_overrides(app: &tp_app::App) {
    let overrides = app.descriptor_overrides();
    if overrides.is_empty() {
        return;
    }
    println!();
    for o in overrides {
        if o.identical {
            println!(
                "descriptor override {} is byte-identical to this build's embedded {} —                  redundant today, stale the next time the shipped descriptor changes; safe to delete",
                o.path.display(),
                o.id
            );
        } else {
            println!(
                "descriptor override {} DIFFERS from this build's embedded {} and is what actually runs.",
                o.path.display(),
                o.id
            );
            println!("  If you customized it: working as intended.");
            println!(
                "  If you did not: it is a stale copy from an older install — delete it, the binary carries the current one."
            );
        }
    }
}

pub fn fmt_uptime(secs: i64) -> String {
    match secs {
        s if s < 0 => "?".to_string(),
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `192.0.2.42` → `192.0.2.42:47400`; anything that already names a port is
/// left alone. `fl discover` accepts a bare host, and `fl pair request` is
/// typed by copying the host out of it, so a bare host here must mean the same
/// port rather than the URL default of 443.
fn with_default_port(addr: &str) -> String {
    use std::net::{IpAddr, SocketAddr};
    if addr.parse::<SocketAddr>().is_ok() {
        return addr.to_string();
    }
    // A bare IPv6 literal is full of colons, so "contains a colon" cannot mean
    // "has a port" until this case is out of the way.
    if let Ok(ip) = addr.parse::<IpAddr>() {
        return match ip {
            IpAddr::V6(v6) => format!("[{v6}]:{}", tp_net::DEFAULT_PORT),
            IpAddr::V4(v4) => format!("{v4}:{}", tp_net::DEFAULT_PORT),
        };
    }
    if addr.contains(':') {
        return addr.to_string(); // host:port, or something we should not guess at
    }
    format!("{addr}:{}", tp_net::DEFAULT_PORT)
}

pub fn run_pair_request(addr: &str) -> Result<()> {
    let app = app()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let my_port = app.peer_listen()?.port;
    let r = rt.block_on(app.pair_request(&with_default_port(addr), my_port))?;

    println!("peer  : {} ({})", r.name, r.device_id);
    println!("their side: {}", r.their_status);
    if r.my_status == tp_net::pairing::PairingStatus::Trusted {
        println!("\nThis machine ALREADY trusts that peer — nothing to approve here.");
        println!("They still have to approve us on their side if they have not.");
    } else {
        println!("\nNothing is trusted yet. On BOTH machines, compare the device ids above,");
        println!("then run:  fl pair approve <device-id>");
    }
    Ok(())
}

pub fn run_pair_list() -> Result<()> {
    let p = app()?.pairings()?;
    if p.pending.is_empty() {
        println!("no pending pairings");
    }
    for x in &p.pending {
        let dir = match x.direction {
            tp_app::Direction::TheyAskedUs => "they asked us",
            tp_app::Direction::WeAskedThem => "we asked them",
        };
        println!("{:<24} {:<14} {}", x.name, dir, x.device_id);
    }
    for x in &p.trusted {
        println!("{:<24} {:<14} {}", x.name, "trusted", x.id);
    }
    // The other half of refusing the newcomer rather than evicting the oldest
    // when the list fills: refusing is only the safer failure if it is loud.
    // A request that silently never appears here is what an attacker filling
    // the list is going for.
    let incoming = p
        .pending
        .iter()
        .filter(|x| matches!(x.direction, tp_app::Direction::TheyAskedUs))
        .count();
    if incoming >= tp_net::pairing::MAX_PENDING_IN {
        println!(
            "\n{incoming} incoming requests — the cap. No new machine can pair until some are\n\
             cleared: fl pair reject <device-id>"
        );
    }
    Ok(())
}

pub fn run_pair_decide(device_id: &str, accept: bool) -> Result<()> {
    match app()?.pair_decide(device_id, accept)? {
        Some(status) => {
            println!("{device_id} → {status:?}");
            println!("this machine will now answer that peer's signed queries");
        }
        None => println!("{device_id} refused and removed"),
    }
    Ok(())
}

pub fn run_pair_revoke(device_id: &str) -> Result<()> {
    app()?.pair_revoke(device_id)?;
    println!("{device_id} revoked and removed");
    println!("its next signed request will be refused; it is not notified");
    Ok(())
}

/// Days of history the rate is taken over, at most.
const GROWTH_WINDOW_DAYS: i64 = 30;

/// Fewer days than this of history is not enough to call anything a rate.
const GROWTH_MIN_SPAN_DAYS: i64 = 7;

/// A yearly growth projection and the numbers it was made from.
#[derive(Debug, PartialEq)]
struct Growth {
    window_days: i64,
    interactive_per_day: f64,
    interactive_row_bytes: f64,
    programmatic_per_day: f64,
    programmatic_row_bytes: f64,
    recent_turns: i64,
    text_bytes_per_day: f64,
    /// File bytes `turn` and its indexes take per byte of text.
    text_storage_ratio: f64,
    bytes_per_year: f64,
}

/// Project yearly growth from what is stored and what each part costs.
///
/// The file is not text. Measured on a real index: 7 MB of kept text in a
/// 0.92 GB file, because the session rows (one per transcript, and a program
/// starts about 200,000 a month) outweigh it, and they grow with sessions, not
/// with words. Dividing the file by its text said "99x its text" and projected
/// that onto the text rate. So the rate is two sums, each over the last
/// `GROWTH_WINDOW_DAYS` (or the whole history if shorter), by when things
/// HAPPENED, not when they were written:
///
/// - per origin, sessions started per day times the bytes one session row of
///   that origin costs (the file's pages for those rows, with the full-text
///   table billed to interactive sessions, divided by their count);
/// - text said per day times what a byte of text costs (`turn`, its indexes
///   and `turn_fts`, over the text's bytes).
///
/// `None` when there is too little history, or nothing indexed at all.
fn project_growth(span_days: i64, volume: &tp_db::query::StorageVolume) -> Option<Growth> {
    let nothing = volume.interactive.sessions + volume.programmatic.sessions == 0
        && volume.text.text_bytes <= 0;
    if span_days < GROWTH_MIN_SPAN_DAYS || nothing {
        return None;
    }
    let window_days = span_days.min(GROWTH_WINDOW_DAYS);
    let per_day = |n: i64| n as f64 / window_days as f64;
    let row_bytes = |c: &tp_db::query::SessionVolume| {
        if c.sessions > 0 {
            c.storage_bytes as f64 / c.sessions as f64
        } else {
            0.0
        }
    };
    let interactive_per_day = per_day(volume.interactive.recent_sessions);
    let interactive_row_bytes = row_bytes(&volume.interactive);
    let programmatic_per_day = per_day(volume.programmatic.recent_sessions);
    let programmatic_row_bytes = row_bytes(&volume.programmatic);
    let text_bytes_per_day = per_day(volume.text.recent_text_bytes);
    let text_storage_ratio = if volume.text.text_bytes > 0 {
        volume.text_storage_bytes as f64 / volume.text.text_bytes as f64
    } else {
        0.0
    };
    let bytes_per_day = interactive_per_day * interactive_row_bytes
        + programmatic_per_day * programmatic_row_bytes
        + text_bytes_per_day * text_storage_ratio;
    Some(Growth {
        window_days,
        interactive_per_day,
        interactive_row_bytes,
        programmatic_per_day,
        programmatic_row_bytes,
        recent_turns: volume.text.recent_turns,
        text_bytes_per_day,
        text_storage_ratio,
        bytes_per_year: bytes_per_day * 365.0,
    })
}

/// How fast this file is growing: a size says nothing without a rate. The old
/// turns are the ones with no other copy (a runtime deletes its transcripts
/// long before floonet would), so an age-based deletion policy would destroy
/// the irreplaceable and keep the redundant.
fn print_growth(app: &tp_app::App, total: i64) -> Result<()> {
    let day = 86_400_000i64;
    let Some(oldest) = app.oldest_activity_ms()? else {
        return Ok(());
    };
    let span_days = ((tp_core::now_ms() - tp_core::Millis::new(oldest)) / day).max(1);
    let volume = app.storage_volume(GROWTH_WINDOW_DAYS)?;
    match project_growth(span_days, &volume) {
        Some(g) => println!(
            "{total} turns, {} sessions over {span_days} days · last {} days: \
             {:.1} interactive sessions/day at {:.1} KB each, \
             {:.0} program-run sessions/day at {:.1} KB each, \
             {:.0} KB of text/day ({} turns) at {:.1}x → about {:.1} GB/year at this rate",
            volume.interactive.sessions + volume.programmatic.sessions,
            g.window_days,
            g.interactive_per_day,
            g.interactive_row_bytes / 1024.0,
            g.programmatic_per_day,
            g.programmatic_row_bytes / 1024.0,
            g.text_bytes_per_day / 1024.0,
            g.recent_turns,
            g.text_storage_ratio,
            g.bytes_per_year / 1e9
        ),
        None => println!(
            "{total} turns over {span_days} days · too little history to project growth \
             (needs {GROWTH_MIN_SPAN_DAYS} days)"
        ),
    }
    Ok(())
}

pub fn run_verify(full: bool) -> Result<()> {
    let app = app()?;
    let path = db_path();
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!("index {} ({:.2} GB)", path.display(), size as f64 / 1e9);

    let (sessions, turns) = app.irreplaceable()?;
    let total: i64 = app.turn_count()?;
    if sessions > 0 {
        println!(
            "{sessions} session(s) / {turns} of {total} turn(s) exist ONLY here — their \
             transcripts are gone from disk, so this file is the last copy. \
             `fl backup <path>` while it is intact."
        );
    } else {
        println!("every indexed session still has its transcript on disk");
    }
    print_growth(&app, total)?;

    // Refused rather than reported wrong: `PRAGMA quick_check` cannot validate
    // the FTS index while another connection holds a write lock, and "locked"
    // is not a corruption finding. The two are acted on differently, so they
    // must not arrive as one value.
    if db_path() == tp_db::daemon_db_path() {
        if let Some(d) = app.daemon_status()? {
            if crate::cmd::read::daemon_is_live(d.pid) {
                anyhow::bail!(
                    "fld is running (pid {}) and holds a lock, so the FTS index cannot be \
                     validated — a check that cannot run is not a clean bill of health.\n\
                     Stop it, verify, start it again:\n\
                     \tlaunchctl bootout gui/$(id -u)/io.teleport.tpd\n\
                     \tfl verify{}\n\
                     \tlaunchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.teleport.tpd.plist",
                    d.pid,
                    if full { " --full" } else { "" }
                );
            }
        }
    }

    let v = app.verify(full)?;
    println!("{}: {}", v.pragma, v.pragma_result);
    println!(
        "sessions whose turn_count disagrees with their turns: {}\n\
         turns with no session: {}\n\
         turns missing from the search index: {}",
        v.miscounted, v.orphans, v.unindexed
    );
    if !v.is_ok() {
        anyhow::bail!(
            "the index has problems. Nothing writes to it any more — floonet reads transcripts \
             where the runtime keeps them and holds no copy of its own — so these rows are \
             leftovers from an older version and no command repairs them. Sessions listed \
             above as ONLY here have no transcript either: that content is reachable only \
             from a backup, if you have one."
        );
    }
    println!("ok");
    Ok(())
}

pub fn run_backup(dest: &std::path::Path) -> Result<()> {
    // Refused rather than overwritten: the file being replaced is the previous
    // backup, and a failed VACUUM INTO onto a destroyed one leaves nothing.
    if dest.exists() {
        anyhow::bail!(
            "{} already exists — refusing to overwrite a backup. Name a new file, or remove it.",
            dest.display()
        );
    }
    let app = app()?;
    let (sessions, turns) = app.irreplaceable()?;

    let (_total, record_err) = app.backup_to(dest)?;
    let size = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if let Some(e) = record_err {
        // The backup is on disk and good; only the bookkeeping failed, which
        // is neither a failed command nor something to hide from `fl version`.
        println!("(could not record this backup: {e} — `fl version` will not know about it)");
    }

    println!(
        "wrote {} ({:.2} GB)\n{sessions} session(s) / {turns} turn(s) in it have no other copy",
        dest.display(),
        size as f64 / 1e9
    );
    println!(
        "Keep {} with it: every address is made from that key, and without it a restored \
         store belongs to another machine.\n\
         To restore: stop fld, remove {db}-wal and {db}-shm, copy the backup over {db}, start fld.",
        tp_net::identity::default_key_path().display(),
        db = db_path().display()
    );
    Ok(())
}

/// Report or change whether this machine accepts peer connections. Every path
/// says what is true now and what still has to happen: a setting in the
/// database does not move a socket that is already bound.
pub fn run_listen(state: Option<&str>, port: Option<u16>) -> Result<()> {
    let app = app()?;
    match state {
        None => {
            let l = app.peer_listen()?;
            // `None`: no daemon to ask, so only the setting is known.
            let open = super::reach::ask_daemon("listen.get", &serde_json::json!({}))
                .and_then(|v| v.get("serving_port").map(|p| p.as_u64()));
            let wanted = l.enabled.then_some(u64::from(l.port));
            if let Some(open) = open.filter(|o| *o != wanted) {
                match open {
                    Some(p) => println!(
                        "STILL listening on port {p}: the setting is {}, and takes effect when fld \
                         restarts:",
                        wanted.map_or("off".to_string(), |w| format!("port {w}"))
                    ),
                    None => println!(
                        "NOT listening — turned on for port {}, but fld does not have it open. \
                         Another program holds the port (see ~/.teleport/tpd.log), or fld has to \
                         restart:",
                        l.port
                    ),
                }
                println!("    launchctl kickstart -k gui/$(id -u)/io.teleport.tpd");
            } else if l.enabled {
                println!("listening on port {} for paired peers", l.port);
            } else {
                println!("NOT listening — this machine cannot be reached by another.");
                println!("  Everything local is unaffected: mailbox, wake, search.");
                println!("  Turn it on with `fl listen on` (then restart fld), or in the panel.");
            }
            match l.configured_port {
                Some(p) => println!("  port {p} (configured)"),
                None => println!("  port {} (default)", tp_net::DEFAULT_PORT),
            }
            Ok(())
        }
        Some(s) => {
            let on = s == "on";
            app.set_peer_listen(on, port)?;
            let l = app.peer_listen()?;
            println!(
                "peer listening {} — port {}",
                if on { "ENABLED" } else { "disabled" },
                l.port
            );
            // Said every time, including when turning it off: a bound socket
            // stays bound, so "disabled" is not true of the running daemon yet.
            println!("  Takes effect when fld restarts:");
            println!("    launchctl kickstart -k gui/$(id -u)/io.teleport.tpd");
            Ok(())
        }
    }
}

#[cfg(test)]
mod default_port_tests {
    use super::with_default_port;

    #[test]
    fn a_bare_host_gets_the_port_that_discover_would_have_probed() {
        // A bare host gets the port `fl discover` would have probed.
        assert_eq!(with_default_port("192.0.2.42"), "192.0.2.42:47400");
        assert_eq!(with_default_port("mac.local"), "mac.local:47400");
    }

    #[test]
    fn an_explicit_port_is_never_second_guessed() {
        assert_eq!(with_default_port("192.0.2.42:47401"), "192.0.2.42:47401");
        assert_eq!(with_default_port("mac.local:8443"), "mac.local:8443");
        assert_eq!(with_default_port("[::1]:47401"), "[::1]:47401");
    }

    #[test]
    fn a_bare_ipv6_literal_is_bracketed_rather_than_read_as_host_colon_port() {
        // "::1" contains colons and names no port: the case that makes the
        // IpAddr parse come before the colon check.
        assert_eq!(with_default_port("::1"), "[::1]:47400");
        assert_eq!(with_default_port("fe80::1"), "[fe80::1]:47400");
    }
}

#[cfg(test)]
mod growth_tests {
    use super::*;
    use tp_db::query::{SessionVolume, StorageVolume, TextVolume};

    /// A machine shaped like the one this was measured on: 7 MB of kept text in
    /// a 0.92 GB file, because 206k program-run session rows (about 1.7 KB each
    /// with their index entries) outweigh everything else; a few hundred
    /// interactive sessions; a program starting about 6,700 sessions a day.
    fn measured_machine() -> StorageVolume {
        StorageVolume {
            text: TextVolume {
                turns: 4_000,
                text_bytes: 7_000_000,
                recent_turns: 600,
                recent_text_bytes: 900_000,
            },
            text_storage_bytes: 21_000_000,
            interactive: SessionVolume {
                sessions: 444,
                recent_sessions: 150,
                storage_bytes: 4_440_000,
            },
            programmatic: SessionVolume {
                sessions: 205_869,
                recent_sessions: 201_000,
                storage_bytes: 350_000_000,
            },
        }
    }

    /// The old line divided the whole file by its text and projected the text
    /// rate with that: 99x, 2.5 GB a year on this machine, while the file grew
    /// by its session rows, which no amount of text predicts. The rate is now
    /// sessions a day times what a session row costs, per origin, plus text a
    /// day times what a byte of text costs.
    #[test]
    fn growth_follows_session_rows_per_day_and_text_per_day_separately() {
        let v = measured_machine();
        let g = project_growth(244, &v).unwrap();
        assert_eq!(g.window_days, 30);
        // 150 interactive sessions in 30 days = 5 a day, 10,000 bytes each.
        assert!((g.interactive_per_day - 5.0).abs() < 1e-9);
        assert!((g.interactive_row_bytes - 10_000.0).abs() < 1e-6);
        // 201,000 in 30 days = 6,700 a day, 350e6 / 205,869 = ~1,700 bytes each.
        assert!((g.programmatic_per_day - 6_700.0).abs() < 1e-9);
        assert!((g.programmatic_row_bytes - 350_000_000.0 / 205_869.0).abs() < 1e-6);
        // 900,000 bytes of text in 30 days = 30,000 a day, billed 3x.
        assert!((g.text_bytes_per_day - 30_000.0).abs() < 1e-9);
        assert!((g.text_storage_ratio - 3.0).abs() < 1e-9);
        let per_day = 5.0 * 10_000.0 + 6_700.0 * (350_000_000.0 / 205_869.0) + 30_000.0 * 3.0;
        assert!((g.bytes_per_year - per_day * 365.0).abs() < 1.0);

        // What the old formula said for the same machine, from the same numbers.
        let live = 920_000_000.0;
        let old = 30_000.0 * (live / 7_000_000.0) * 365.0;
        assert!(
            g.bytes_per_year > 2.0 * old,
            "{} vs the old {old}: the old line must not come back",
            g.bytes_per_year
        );
    }

    /// A program that runs and says nothing storable still grows the file; the
    /// old projection needed text to say anything at all.
    #[test]
    fn program_runs_alone_are_a_growth_rate() {
        let mut v = measured_machine();
        v.text = TextVolume {
            turns: 0,
            text_bytes: 0,
            recent_turns: 0,
            recent_text_bytes: 0,
        };
        v.text_storage_bytes = 0;
        v.interactive = SessionVolume {
            sessions: 0,
            recent_sessions: 0,
            storage_bytes: 0,
        };
        let g = project_growth(244, &v).unwrap();
        assert!(g.bytes_per_year > 3.0e9, "{g:?}");
        assert_eq!(g.text_bytes_per_day, 0.0);
        assert_eq!(g.interactive_per_day, 0.0);
    }

    #[test]
    fn a_short_history_is_averaged_over_what_exists_and_a_tiny_one_is_not_projected() {
        let v = measured_machine();
        let g = project_growth(10, &v).unwrap();
        assert_eq!(g.window_days, 10, "30 days of rate from 10 days of data");
        assert!((g.programmatic_per_day - 20_100.0).abs() < 1e-9);
        assert_eq!(project_growth(3, &v), None);
    }

    #[test]
    fn an_empty_index_is_not_projected() {
        let empty = SessionVolume {
            sessions: 0,
            recent_sessions: 0,
            storage_bytes: 0,
        };
        let v = StorageVolume {
            text: TextVolume {
                turns: 0,
                text_bytes: 0,
                recent_turns: 0,
                recent_text_bytes: 0,
            },
            text_storage_bytes: 0,
            interactive: empty,
            programmatic: empty,
        };
        assert_eq!(project_growth(244, &v), None);
    }
}
