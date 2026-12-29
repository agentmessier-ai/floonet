#![allow(clippy::print_stdout)]
//! `fl index` — build or refresh the session index from the runtimes' own
//! transcripts. See README.md, "The session index".

use crate::app;
use anyhow::Result;

pub fn run_index(
    limit: Option<usize>,
    runtime: Option<String>,
    no_check_missing: bool,
) -> Result<()> {
    let app = app()?;
    // The session rows have a foreign key to `machine`; a CLI that has never
    // registered anything on this machine still has to be able to index.
    app.ensure_self_machine()?;
    let opts = tp_app::index::IndexOptions {
        limit,
        runtime,
        check_missing: !no_check_missing,
    };
    let s = app.index_sessions(&opts)?;
    println!(
        "index: {} files seen ({} parsed, {} unchanged, {} skipped), {} session(s), {} turn(s), \
         {} source(s) gone",
        s.files_seen,
        s.files_parsed,
        s.files_unchanged,
        s.files_skipped,
        s.sessions,
        s.turns,
        s.content_missing
    );
    Ok(())
}
