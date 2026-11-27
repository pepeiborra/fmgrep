//! Which index a search or `serve` reads.

use std::path::{Path, PathBuf};

use crate::index::INDEX_DIR;
use crate::manifest::{BLOBS_SHARD, MANIFEST_BIN, MANIFEST_JSON};

pub struct Located {
    pub index_dir: PathBuf,
    /// The tree a files-source index reads: the parent of a [`INDEX_DIR`].
    pub root: Option<PathBuf>,
}

/// A regular file called [`INDEX_DIR`], which holds the address of a server.
pub struct Witness {
    /// Absolute: the walk runs on the canonical path.
    pub file: PathBuf,
    pub addr: String,
}

/// What lies nearest to a start: an index, a witness file, or neither.
pub enum Near {
    Index(Located),
    Witness(Witness),
    /// The message of a search that finds neither.
    Missing(String),
}

/// `start` itself when it holds an index, else what the nearest
/// [`INDEX_DIR`] at or above it is: a directory is an index, a file a
/// witness. Fails on a bad witness, or on a `start` that does not resolve.
pub fn near(start: &Path) -> Result<Near, String> {
    let abs = std::fs::canonicalize(start)
        .map_err(|e| format!("error: cannot resolve {}: {e}", start.display()))?;
    if is_index(&abs) {
        let root = (abs.file_name() == Some(INDEX_DIR.as_ref()))
            .then(|| abs.parent().map(Path::to_path_buf))
            .flatten();
        return Ok(Near::Index(Located {
            index_dir: start.to_path_buf(),
            root,
        }));
    }
    // A dangling link exists: it is a bad witness, not an absence.
    let hit = abs.ancestors().find_map(|dir| {
        let p = dir.join(INDEX_DIR);
        p.symlink_metadata().ok()?;
        Some((dir, p.metadata()))
    });
    match hit {
        Some((dir, Ok(meta))) if meta.is_dir() => Ok(Near::Index(Located {
            index_dir: dir.join(INDEX_DIR),
            root: Some(dir.to_path_buf()),
        })),
        // Reading a FIFO would block for ever.
        Some((dir, Ok(meta))) if !meta.is_file() => Err(format!(
            "error: {} is neither an index directory nor a file",
            dir.join(INDEX_DIR).display()
        )),
        Some((dir, _)) => read_witness(&dir.join(INDEX_DIR)).map(Near::Witness),
        None if has_manifest(&abs) => Ok(Near::Missing(format!(
            "error: {} has no {BLOBS_SHARD}",
            abs.display()
        ))),
        None => Ok(Near::Missing(format!(
            "error: no {INDEX_DIR} index in {} or any parent; run `fmgrep index` at the corpus root",
            abs.display()
        ))),
    }
}

/// The index that [`near`] finds; a witness is refused, not walked past.
pub fn locate(start: &Path) -> Result<Located, String> {
    match near(start)? {
        Near::Index(found) => Ok(found),
        Near::Missing(e) => Err(e),
        Near::Witness(w) => Err(format!(
            "error: {} is a witness file that names the server at {}, not an index; \
             pass an index directory",
            w.file.display(),
            w.addr
        )),
    }
}

/// The first line that holds a value is HOST:PORT; blank lines and lines
/// that start with `#` are skipped.
fn read_witness(file: &Path) -> Result<Witness, String> {
    let shown = file.display();
    let text =
        std::fs::read_to_string(file).map_err(|e| format!("error: cannot read {shown}: {e}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut addr = None;
    for (n, line) in text.lines().enumerate() {
        let v = line.trim();
        if v.is_empty() || v.starts_with('#') {
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "error: {shown}:{}: a second value ({v}); the file holds one HOST:PORT",
                n + 1
            ));
        }
        if !is_host_port(v) {
            let hint = if v.matches(':').count() > 1 && !v.starts_with('[') {
                " (write an IPv6 address in brackets)"
            } else {
                ""
            };
            return Err(format!(
                "error: {shown}:{}: {v} is not HOST:PORT{hint}",
                n + 1
            ));
        }
        addr = Some(v.to_owned());
    }
    let addr = addr.ok_or_else(|| format!("error: {shown} holds no HOST:PORT"))?;
    Ok(Witness {
        file: file.to_path_buf(),
        addr,
    })
}

fn is_host_port(v: &str) -> bool {
    let Some((host, port)) = v.rsplit_once(':') else {
        return false;
    };
    let valid_host = if host.contains(['[', ']']) {
        host.strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .is_some_and(|inner| !inner.is_empty() && !inner.contains(['[', ']']))
    } else {
        !host.is_empty() && !host.contains(':')
    };
    valid_host
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && !v.contains(|c: char| c == '/' || c.is_whitespace() || c.is_control())
}

/// A manifest alone could be a corpus file; the blob shard makes it an index.
fn is_index(dir: &Path) -> bool {
    has_manifest(dir) && dir.join(BLOBS_SHARD).is_file()
}

/// A manifest, or the `manifest.json` of an older fmgrep: found, then
/// refused by its format.
fn has_manifest(dir: &Path) -> bool {
    dir.join(MANIFEST_BIN).is_file() || dir.join(MANIFEST_JSON).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_at(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(MANIFEST_BIN), "").unwrap();
        std::fs::write(dir.join(BLOBS_SHARD), "").unwrap();
    }

    fn canon(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap()
    }

    #[test]
    fn finds_the_dotdir_from_a_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        index_at(&tmp.path().join(INDEX_DIR));
        let sub = tmp.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let got = locate(&sub).unwrap();
        assert_eq!(got.index_dir, canon(tmp.path()).join(INDEX_DIR));
        assert_eq!(got.root, Some(canon(tmp.path())));
    }

    #[test]
    fn an_index_dir_is_taken_as_given() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("idx");
        index_at(&idx);
        // A dotdir above does not win over an index given directly.
        index_at(&tmp.path().join(INDEX_DIR));
        let got = locate(&idx).unwrap();
        assert_eq!((got.index_dir, got.root), (idx, None));
    }

    #[test]
    fn nearest_dotdir_wins() {
        let tmp = tempfile::tempdir().unwrap();
        index_at(&tmp.path().join(INDEX_DIR));
        let inner = tmp.path().join("inner");
        index_at(&inner.join(INDEX_DIR));
        let got = locate(&inner.join(INDEX_DIR)).unwrap();
        assert_eq!(got.root, Some(canon(&inner)));
        let got = locate(&inner).unwrap();
        assert_eq!(got.index_dir, canon(&inner).join(INDEX_DIR));
    }

    /// So that a search refuses it by its format.
    #[test]
    fn an_index_of_an_older_fmgrep_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        std::fs::write(idx.join(MANIFEST_JSON), "{}").unwrap();
        std::fs::write(idx.join(BLOBS_SHARD), "").unwrap();
        let got = locate(&idx).unwrap();
        assert_eq!((got.index_dir, got.root), (idx, None));
    }

    #[test]
    fn a_manifest_alone_is_corpus_not_index() {
        for name in [MANIFEST_BIN, MANIFEST_JSON] {
            let tmp = tempfile::tempdir().unwrap();
            index_at(&tmp.path().join(INDEX_DIR));
            std::fs::write(tmp.path().join(name), "{}").unwrap();
            let got = locate(tmp.path()).unwrap();
            assert_eq!(got.index_dir, canon(tmp.path()).join(INDEX_DIR));
        }
    }

    #[test]
    fn a_manifest_without_blobs_is_named_when_nothing_is_found() {
        for name in [MANIFEST_BIN, MANIFEST_JSON] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join(name), "{}").unwrap();
            match locate(tmp.path()) {
                Err(e) => assert!(e.contains(BLOBS_SHARD), "{e}"),
                // Only possible when some ancestor of the temp dir holds one.
                Ok(got) => assert!(!got.index_dir.starts_with(canon(tmp.path()))),
            }
        }
    }

    #[test]
    fn no_dotdir_above_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let err = match locate(tmp.path()) {
            Err(e) => e,
            // Only possible when some ancestor of the temp dir holds one.
            Ok(got) => return assert!(!got.index_dir.starts_with(canon(tmp.path()))),
        };
        assert!(
            err.contains(INDEX_DIR) && err.contains("fmgrep index"),
            "{err}"
        );
        let err = locate(&tmp.path().join("missing")).err().unwrap();
        assert!(err.starts_with("error: cannot resolve"), "{err}");
    }

    fn witness_at(dir: &Path, text: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(INDEX_DIR), text).unwrap();
    }

    fn witness_of(near: Result<Near, String>) -> (PathBuf, String) {
        match near {
            Ok(Near::Witness(w)) => (w.file, w.addr),
            Ok(_) => panic!("not a witness"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn a_witness_two_levels_up_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        witness_at(tmp.path(), "# team\n\r\n  h:7777  \r\n");
        let sub = tmp.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let got = witness_of(near(&sub));
        assert_eq!(
            got,
            (canon(tmp.path()).join(INDEX_DIR), "h:7777".to_owned())
        );
    }

    #[test]
    fn the_nearest_of_index_and_witness_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("inner");
        // A witness above an index: the index.
        witness_at(tmp.path(), "h:1\n");
        index_at(&inner.join(INDEX_DIR));
        assert!(matches!(near(&inner), Ok(Near::Index(_))));
        // An index above a witness: the witness.
        let tmp = tempfile::tempdir().unwrap();
        index_at(&tmp.path().join(INDEX_DIR));
        witness_at(&tmp.path().join("inner"), "h:2\n");
        assert_eq!(witness_of(near(&tmp.path().join("inner"))).1, "h:2");
    }

    #[test]
    fn a_bad_witness_names_its_file_and_line() {
        for (text, want) in [
            ("h:1\nh:2\n", ":2: a second value (h:2)"),
            ("\n# c\nh:1/a/b\n", ":3: h:1/a/b is not HOST:PORT"),
            ("h:x\n", ":1: h:x is not HOST:PORT"),
            (
                "::1:1\n",
                ":1: ::1:1 is not HOST:PORT (write an IPv6 address in brackets)",
            ),
            ("h:1 h:2\n", ":1: h:1 h:2 is not HOST:PORT"),
            ("[]:7777\n", ":1: []:7777 is not HOST:PORT"),
            ("[[::1]]:7777\n", ":1: [[::1]]:7777 is not HOST:PORT"),
            ("[a]b:7777\n", ":1: [a]b:7777 is not HOST:PORT"),
            ("a[:7777\n", ":1: a[:7777 is not HOST:PORT"),
            ("h:0\n", ":1: h:0 is not HOST:PORT"),
            ("[::1]:0\n", ":1: [::1]:0 is not HOST:PORT"),
            ("h:+7777\n", ":1: h:+7777 is not HOST:PORT"),
            ("host\x07:7777\n", ":1: host\x07:7777 is not HOST:PORT"),
            ("", " holds no HOST:PORT"),
            ("# only\n\n", " holds no HOST:PORT"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            witness_at(tmp.path(), text);
            let file = canon(tmp.path()).join(INDEX_DIR);
            let err = near(tmp.path()).err().expect(text);
            assert!(
                err.starts_with(&format!("error: {}", file.display())),
                "{err}"
            );
            assert!(err.contains(want), "{err}");
        }
        let tmp = tempfile::tempdir().unwrap();
        witness_at(tmp.path(), "[::1]:7777\n");
        assert_eq!(witness_of(near(tmp.path())).1, "[::1]:7777");
        let tmp = tempfile::tempdir().unwrap();
        witness_at(tmp.path(), "\u{feff}h:1\n");
        assert_eq!(witness_of(near(tmp.path())).1, "h:1");
    }

    #[test]
    fn a_dangling_link_or_a_fifo_is_an_error_not_a_walk_past() {
        let tmp = tempfile::tempdir().unwrap();
        index_at(&tmp.path().join(INDEX_DIR));
        let inner = tmp.path().join("in");
        std::fs::create_dir_all(&inner).unwrap();
        std::os::unix::fs::symlink("nowhere", inner.join(INDEX_DIR)).unwrap();
        let err = near(&inner).err().unwrap();
        assert!(
            err.contains("cannot read") && err.contains(INDEX_DIR),
            "{err}"
        );
        std::fs::remove_file(inner.join(INDEX_DIR)).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(inner.join(INDEX_DIR))
            .status()
            .map(|s| s.success());
        if made.unwrap_or(false) {
            let err = near(&inner).err().unwrap();
            assert!(
                err.contains("neither an index directory nor a file"),
                "{err}"
            );
        }
    }

    #[test]
    fn an_unreadable_witness_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        witness_at(tmp.path(), "h:1\n");
        let file = tmp.path().join(INDEX_DIR);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&file).is_ok() {
            return; // root reads it anyway
        }
        let err = near(tmp.path()).err().unwrap();
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn locate_refuses_a_witness_and_does_not_walk_past_it() {
        let tmp = tempfile::tempdir().unwrap();
        index_at(&tmp.path().join(INDEX_DIR));
        witness_at(&tmp.path().join("inner"), "h:2\n");
        let err = locate(&tmp.path().join("inner")).err().unwrap();
        assert!(
            err.contains("is a witness file") && err.contains("h:2"),
            "{err}"
        );
    }
}
