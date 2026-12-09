//! A synchronous watchman client with no async runtime: interfaces with
//! watchman to monitor paths of a tree and report which paths changed since a
//! clock taken earlier. Used by fmgrep to discover local changes.
//!
//! Scope: this crate speaks to the watchman daemon (finds it, takes a
//! [`Token`], queries what changed since a clock) and reports why a call
//! failed. Policy and persistence stay with the caller: caching tokens,
//! per-call time budgets, user-facing warnings, and socket or binary selection
//! (`$WATCHMAN_SOCK` and test stand-ins are passed as arguments, not read via
//! global hooks).

#[cfg(unix)]
mod client;
#[cfg(unix)]
pub mod fs;
#[cfg(unix)]
mod poison;
pub mod prune;
#[cfg(unix)]
mod watchman;

#[cfg(all(unix, any(test, feature = "fake")))]
pub mod daemon;
#[cfg(all(unix, any(test, feature = "fake")))]
pub mod fake;

#[cfg(unix)]
pub use watchman::{Watchman, hides, late_find, ticked};

use serde::{Deserialize, Serialize};

/// A watchman clock of the watch on a tree, and the daemon that gave it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Token {
    pub sock: String,
    pub watch: String,
    /// The tree, relative to `watch`.
    pub relative: String,
    pub clock: String,
}

#[cfg(all(test, unix))]
mod tests;
