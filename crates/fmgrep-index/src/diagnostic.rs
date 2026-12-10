//! What a load or a search leaves out of its answer, as values. The code
//! that finds such a case adds an entry to a list that its caller passes
//! down; only the command line prints them, in the order found.

use std::fmt;
use std::io::Write;
use std::path::PathBuf;

/// A case that the answer lacks something for, and the reason.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Diagnostic {
    /// A file left out of the answer: it cannot be read, is over 2 GiB, or
    /// cannot be looked at.
    Skipped { path: PathBuf, why: String },
    /// A directory that could not be listed: what is new under it is
    /// missing. `dir` is empty when the error names none.
    Unlisted { dir: PathBuf, why: String },
    /// A warning of git status about a directory it could not open, as git
    /// wrote it, when the client cannot read it: without `warning: `.
    Git(String),
    /// An untracked directory that git status could not open, so that it
    /// lists none of the files in it. `dir` is as git writes it: `nd/`.
    Unopened { dir: String, why: String },
    /// The planner's account of a search under `FMGREP_VERBOSE=2`: whole
    /// lines, each ending in a newline.
    Plan(String),
    /// An indexed file left out of the answer: it is missing, cannot be
    /// read or statted, or is no longer text.
    Excluded { path: PathBuf, why: String },
    /// Over half of the `files` indexed files are missing under `root`.
    MostlyGone {
        gone: usize,
        files: usize,
        root: PathBuf,
    },
    /// A note of `FMGREP_VERBOSE`, without its `note: ` prefix.
    Note(String),
    /// A warning of the check of what changed since the index, without its
    /// `warning: ` prefix: `status` prints it as one of its own lines.
    Check(String),
    /// A warning of a search through a server, without its `warning: ` prefix.
    Warning(String),
    /// A checkout's record that cannot be saved, as `Warning`: the pin then
    /// says nothing of the same cause.
    Unsaved(String),
}

/// The line printed for an entry, with its `warning: ` prefix.
impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Skipped { path, why } => {
                write!(f, "warning: skipping {}: {why}", path.display())
            }
            Self::Unlisted { dir, why } => {
                let at = match dir.as_os_str().is_empty() {
                    true => String::new(),
                    false => format!("{}: ", dir.display()),
                };
                write!(
                    f,
                    "warning: cannot list {at}{why}; files under it may be missing from the answer"
                )
            }
            Self::Git(text) => write!(f, "warning: git status: {text}"),
            Self::Unopened { dir, why } => write!(
                f,
                "warning: git status: could not open directory '{dir}': {why}; untracked files \
                 under it are not searched"
            ),
            Self::Plan(text) => f.write_str(text.strip_suffix('\n').unwrap_or(text)),
            Self::Excluded { path, why } => {
                write!(f, "warning: excluding {}: {why}", path.display())
            }
            Self::MostlyGone { gone, files, root } => write!(
                f,
                "warning: excluding {gone} of {files} indexed files, missing under {}",
                root.display()
            ),
            Self::Note(text) => write!(f, "note: {text}"),
            Self::Check(line) | Self::Warning(line) | Self::Unsaved(line) => {
                write!(f, "warning: {line}")
            }
        }
    }
}

/// Prints a line on stderr with one write call, as `eprintln!` does not: it
/// writes each piece of its arguments apart, so that processes sharing a
/// pipe tear each other's lines. A line longer than the pipe's atomic
/// write size (`PIPE_BUF`) can still be cut. A failed write is ignored.
#[macro_export]
macro_rules! eprintln_whole {
    ($($arg:tt)*) => {
        $crate::diagnostic::line_to(&mut ::std::io::stderr().lock(), format_args!($($arg)*))
    };
}

#[doc(hidden)]
pub fn line_to(out: &mut dyn Write, args: fmt::Arguments<'_>) {
    let mut line = fmt::format(args);
    line.push('\n');
    let _ = out.write_all(line.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::{Diagnostic, line_to};

    /// Counts the write calls that reach it.
    struct Writes(Vec<Vec<u8>>);

    impl std::io::Write for Writes {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_line_is_one_write_that_ends_in_a_newline() {
        let mut w = Writes(Vec::new());
        line_to(&mut w, format_args!("warning: skipping {}: {}", "a b", 7));
        assert_eq!(w.0, [b"warning: skipping a b: 7\n".to_vec()]);
    }

    #[test]
    fn a_skipped_file_reads_as_rg_names_it() {
        let d = Diagnostic::Skipped {
            path: "/src/new.c".into(),
            why: "cannot read (Permission denied (os error 13))".into(),
        };
        assert_eq!(
            d.to_string(),
            "warning: skipping /src/new.c: cannot read (Permission denied (os error 13))"
        );
    }

    #[test]
    fn a_directory_not_listed_says_what_may_be_missing() {
        let d = Diagnostic::Unlisted {
            dir: "/src/newdir".into(),
            why: "Permission denied (os error 13)".into(),
        };
        assert_eq!(
            d.to_string(),
            "warning: cannot list /src/newdir: Permission denied (os error 13); files under \
             it may be missing from the answer"
        );
        let none = Diagnostic::Unlisted {
            dir: "".into(),
            why: "loop detected".into(),
        };
        assert_eq!(
            none.to_string(),
            "warning: cannot list loop detected; files under it may be missing from the answer"
        );
    }

    #[test]
    fn a_directory_git_cannot_open_says_what_is_not_searched() {
        let d = Diagnostic::Unopened {
            dir: "nd/".into(),
            why: "Permission denied".into(),
        };
        assert_eq!(
            d.to_string(),
            "warning: git status: could not open directory 'nd/': Permission denied; \
             untracked files under it are not searched"
        );
    }
}
