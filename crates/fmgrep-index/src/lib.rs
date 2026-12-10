//! The index of fmgrep: the walk of a tree, the sharded FM-index built from
//! it, and the searches answered from it, as the `fmgrep` command runs them.
//!
//! The items serve the `fmgrep` binary and its benchmark harness; they are
//! not a stable API.

#![warn(clippy::print_stderr)]
// Their docs link to the private items they build on.
#![allow(rustdoc::private_intra_doc_links)]

mod automaton;
pub mod binary;
mod blobs;
mod cursor;
pub mod diagnostic;
mod docs;
mod env;
pub mod expr;
pub mod fetch;
pub mod filter;
mod fold;
pub mod hooks;
pub mod index;
pub mod manifest;
pub mod matching;
pub mod pattern;
mod plan;
mod pool;
mod probe;
pub mod query;
pub mod served;
pub mod sharded;
pub mod sink;
pub mod source;
mod term;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
#[cfg(test)]
mod tests;
mod unified;
pub mod verbose;
mod verify;
pub mod walk;
pub mod wire;

pub use pattern::plain_literal;
pub use term::RegexError;
pub use unified::UNIFIED_SEPARATOR;
#[cfg(test)]
use walk::for_each_index_doc;
pub use walk::{DocMeta, Document, Stamp, discover_index_meta};
