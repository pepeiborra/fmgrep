//! The helpers that the tests of this crate share.

pub use crate::hooks::*;

pub mod support;
#[cfg(unix)]
pub use fmgrep_watchman::daemon as watchman;
