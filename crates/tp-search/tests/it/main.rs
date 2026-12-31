//! Every integration test for this crate, linked as one binary so the crate
//! pays one link step rather than one per test file.

mod budget;
mod complete_answers;
mod conformance;
mod excerpt_utf8;
mod redaction_excerpt;
mod tail_scan;
