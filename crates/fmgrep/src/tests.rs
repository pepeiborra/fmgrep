//! Tests over the real command line, and the helpers every test module shares.

mod drive;
mod expr;
pub(crate) mod filter;
mod index;
mod json;
mod matches;
mod output;
mod serve;
#[cfg(unix)]
mod served;
pub(crate) mod support;
#[cfg(unix)]
mod watched;
#[cfg(unix)]
pub(crate) use fmgrep_watchman::daemon as watchman;

use std::path::{Path, PathBuf};

use crate::cli::{Outcome, dispatch};
use crate::index::INDEX_DIR;
use crate::manifest::{BLOBS_SHARD, DOCS_SHARD, read_manifest};
use crate::matching::QueryOutput;
use crate::pattern::{PreparedPattern, count_overlapping};
use crate::query::run_query;
use crate::wire::OutputReport;
use support::*;

pub use fmgrep_index::hooks::*;

/// Note the warnings of the check among `entries`, and the notes (a server's
/// that watchman answers again: tests are not verbose), as this thread's
/// searches give them.
pub fn note_entries(entries: &[crate::diagnostic::Diagnostic]) {
    use crate::diagnostic::Diagnostic;
    for d in entries {
        match d {
            Diagnostic::Check(line) | Diagnostic::Note(line) => {
                NOTES.with_borrow(|n| n.lock().unwrap().push(line.clone()))
            }
            _ => {}
        }
    }
}
