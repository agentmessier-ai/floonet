//! The commands, grouped by the surface they serve. `main.rs` keeps the clap
//! definitions, the shared small helpers (paths, ids, time parsing) and
//! `main()` itself; each module here is one command family. Everything is
//! re-exported from the crate root so `mcp.rs` addresses them as `crate::`.

pub mod doctor;
pub mod index;
pub mod mcp_http;
pub mod net;
pub mod reach;
pub mod read;
