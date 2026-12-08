//! fmgrep is indexed grep: it prints what ripgrep prints, answered from a
//! persistent, sharded FM-index built once per tree.
//!
//! ```sh
//! cargo install fmgrep
//! fmgrep index                        # writes ./.fmgrep
//! fmgrep HscEnv                       # as rg HscEnv
//! fmgrep -l 'Dyn[A-Z]\w+'             # a PATTERN is a regex; -F makes it a literal
//! fmgrep --expr 'HscEnv AND (DynFlags OR /Dyn[A-Z]\w+/)'
//! ```
//!
//! How a search runs:
//!
//! 1. `index` walks the tree, cuts it into shards and builds one docfm blob
//!    per shard into `.fmgrep/blobs.shard`.
//! 2. A search maps `blobs.shard` and, unless the index was built with
//!    `--store-docs`, asks watchman what changed since the last search, or
//!    else stats every file against its stamp, and every directory the
//!    index recorded, listing the changed ones for files added since.
//! 3. Each term probes every shard: a literal by backward search, `-i` by a
//!    case-folding walk, a pattern by its required literal or a reversed-DFA
//!    walk. The result is exact documents or candidates.
//! 4. Candidates, changed and added files are read from the tree (or
//!    `docs.shard`), then searched and printed by ripgrep's own crates.
//!
//! Reference, as paths in the repository:
//!
//! - `docs/index-format.md`: the on-disk layout, the walk and staleness.
//! - `docs/protocol.md`: `serve`, `--server` and the `--json` shapes.
//! - `docs/shared-server.md`: a shared server, searched from a checkout.
//! - `docs/tuning.md`: the `FMGREP_*` environment variables.
//! - `fmgrep --help`: the command line.
//!
//! The library items serve the binary and its benchmark harness; they are
//! not a stable API.

mod automaton;
mod base64;
mod baseline;
mod binary;
mod blobs;
mod checkout;
mod cli;
mod cursor;
mod diagnostic;
mod docs;
mod env;
mod events;
mod expr;
mod fetch;
mod filter;
mod fold;
mod index;
mod manifest;
mod matching;
mod merge;
mod output;
mod pattern;
mod plan;
mod probe;
mod query;
mod remote;
mod served;
mod sharded;
mod sink;
mod source;
mod term;
#[cfg(test)]
mod tests;
mod unified;
mod verbose;
mod verify;
mod walk;
mod wire;

use fmgrep_vcs as vcs;

pub use cli::run;
pub use pattern::plain_literal;
pub use walk::{DocMeta, discover_index_meta};

use term::RegexError;
use unified::UNIFIED_SEPARATOR;
#[cfg(test)]
use walk::for_each_index_doc;
use walk::{Document, Stamp};
