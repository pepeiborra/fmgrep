//! The files a repository tracks, from its index file.

use crate::Repo;

/// One entry of the index, as `git ls-files -s -v` lists it.
pub struct Entry<'a> {
    /// `H` for a tracked file, `M` for an unmerged one, `S` for one that a
    /// sparse checkout leaves out; in lowercase when it is assume-unchanged.
    pub tag: u8,
    /// The file's mode in octal: `100644`, `120000`, `160000` for a submodule.
    pub mode: &'a str,
    /// The blob's id in hex.
    pub oid: &'a str,
    pub path: &'a [u8],
}

impl Entry<'_> {
    /// Whether git status cannot see the file: skip-worktree or
    /// assume-unchanged.
    pub fn hidden(&self) -> bool {
        self.tag == b'S' || self.tag.is_ascii_lowercase()
    }

    pub fn is_submodule(&self) -> bool {
        self.mode == "160000"
    }
}

impl Repo {
    /// Each entry of the index, in git's order. From the index file when
    /// it can be read (versions 2 to 4, split and sparse indexes, either
    /// hash); else from `git ls-files`.
    pub fn tracked(
        &self,
        mut each: impl FnMut(&Entry<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Ok(index) = self.read_index() else {
            return self.tracked_by_git(each);
        };
        use gix_index::entry::Flags;
        // With `core.sparseCheckout`, git clears skip-worktree on the files
        // that the work tree holds, which this does not.
        let skipped = index
            .entries()
            .iter()
            .any(|e| e.flags.contains(Flags::SKIP_WORKTREE));
        if index.is_sparse() || (skipped && self.sparse()) {
            return self.tracked_by_git(each);
        }
        for e in index.entries() {
            let mut tag = match e.flags.stage_raw() {
                0 => b'H',
                _ => b'M',
            };
            let mode = e.mode.bits();
            if e.flags.stage_raw() == 0 && e.flags.contains(Flags::SKIP_WORKTREE) {
                tag = b'S';
            }
            if e.flags.contains(Flags::ASSUME_VALID) {
                tag = tag.to_ascii_lowercase();
            }
            let (mode, oid) = (format!("{mode:06o}"), e.id.to_string());
            each(&Entry {
                tag,
                mode: &mode,
                oid: &oid,
                path: e.path(&index).as_ref(),
            })?;
        }
        Ok(())
    }

    /// Whether `core.sparseCheckout` is on, or cannot be told.
    fn sparse(&self) -> bool {
        let Ok(listed) = self.listed() else {
            return true;
        };
        let on = crate::values(&listed, "core.sparsecheckout");
        crate::bool_or_str(&on).as_deref() != Some("false")
    }

    /// The index file, without checking its checksum: git does not check it
    /// either (only `git fsck` does), and hashing all of a large index would
    /// cost more than reading it.
    fn read_index(&self) -> Result<gix_index::File, String> {
        let options = gix_index::decode::Options::default();
        let path = self.path("index");
        gix_index::File::at(path, self.hash_kind(), true, options).map_err(|e| e.to_string())
    }

    /// [`Repo::tracked`] from `git ls-files -s -v -z`.
    fn tracked_by_git(
        &self,
        mut each: impl FnMut(&Entry<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        #[cfg(test)]
        GIT_READS.with(|n| n.set(n.get() + 1));
        let listed = crate::git(self.top(), &["ls-files", "-z", "-s", "-v"])?;
        for r in crate::records(&listed) {
            // `<tag> <mode> <oid> <stage>\t<path>`.
            let bad = || "git ls-files printed an entry it should not".to_owned();
            let tab = r.iter().position(|&b| b == b'\t').ok_or_else(bad)?;
            let head = std::str::from_utf8(&r[..tab]).map_err(|_| bad())?;
            let mut fields = head.split(' ');
            let (Some(tag), Some(mode), Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(bad());
            };
            each(&Entry {
                tag: *tag.as_bytes().first().ok_or_else(bad)?,
                mode,
                oid,
                path: &r[tab + 1..],
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// How many times `tracked` fell back to git on this thread.
    static GIT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{git, line, records};

    fn init(top: &Path, args: &[&str]) {
        let mut all = vec!["init", "-q", "-b", "main"];
        all.extend(args);
        git(top, &all).unwrap();
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com")] {
            git(top, &["config", k, v]).unwrap();
        }
    }

    fn write(top: &Path, name: &str, text: &str) {
        let path = top.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The entries of `git ls-files -s -v -z`, as `tracked` gives them:
    /// tag, mode, oid and path.
    fn said(top: &Path) -> Vec<String> {
        let out = git(top, &["ls-files", "-z", "-s", "-v"]).unwrap();
        records(&out)
            .map(|r| {
                let r = String::from_utf8_lossy(r).into_owned();
                let (head, path) = r.split_once('\t').unwrap();
                let f: Vec<&str> = head.split(' ').collect();
                format!("{} {} {} {path}", f[0], f[1], f[2])
            })
            .collect()
    }

    /// `tracked`, which must read the index file and never run git.
    fn read(top: &Path) -> Vec<String> {
        let (out, by_git) = tracked(top);
        assert_eq!(by_git, 0, "the index file is read, not git");
        out
    }

    /// `tracked`, which must fall back to `git ls-files`.
    fn read_by_git(top: &Path) -> Vec<String> {
        let (out, by_git) = tracked(top);
        assert_eq!(by_git, 1, "git is asked");
        out
    }

    fn tracked(top: &Path) -> (Vec<String>, usize) {
        let repo = Repo::discover(top).unwrap();
        let before = GIT_READS.with(|n| n.get());
        let mut out = Vec::new();
        repo.tracked(|e| {
            let path = String::from_utf8_lossy(e.path);
            out.push(format!("{} {} {} {path}", e.tag as char, e.mode, e.oid));
            Ok(())
        })
        .unwrap();
        (out, GIT_READS.with(|n| n.get()) - before)
    }

    /// The entries of the index file are those of `git ls-files -s -v`, in
    /// every shape of index: version 2 and 4, a split index, intent to add,
    /// skip-worktree, assume-unchanged, a submodule, a conflict and SHA-256
    /// ids. (A sparse index is compared in the tests below.)
    #[test]
    fn tracked_is_what_git_says() {
        for (name, args) in [
            ("sha1", &[][..]),
            ("sha256", &["--object-format=sha256"][..]),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let top = std::fs::canonicalize(tmp.path()).unwrap();
            init(&top, args);
            for f in ["a.txt", "d/b.txt", "d/e/c.txt", ".gitattributes"] {
                write(&top, f, f);
            }
            git(&top, &["add", "."]).unwrap();
            git(&top, &["commit", "-q", "-m", "one"]).unwrap();
            assert_eq!(read(&top), said(&top), "{name}: v2");
            git(&top, &["update-index", "--index-version", "4"]).unwrap();
            assert_eq!(read(&top), said(&top), "{name}: v4");
            git(&top, &["update-index", "--index-version", "3"]).unwrap();
            write(&top, "new.txt", "new");
            git(&top, &["add", "-N", "new.txt"]).unwrap();
            assert_eq!(read(&top), said(&top), "{name}: intent to add");
            git(&top, &["update-index", "--skip-worktree", "d/b.txt"]).unwrap();
            git(&top, &["update-index", "--assume-unchanged", "a.txt"]).unwrap();
            let got = read(&top);
            assert_eq!(got, said(&top), "{name}: hidden");
            assert!(
                got.iter().any(|e| e.starts_with("S ")) && got.iter().any(|e| e.starts_with("h "))
            );
            git(&top, &["update-index", "--no-skip-worktree", "d/b.txt"]).unwrap();
            assert_eq!(
                read(&top),
                said(&top),
                "{name}: one no longer skip-worktree"
            );
            git(&top, &["update-index", "--no-assume-unchanged", "a.txt"]).unwrap();
            assert_eq!(read(&top), said(&top), "{name}: none hidden");
            let oid = line(git(&top, &["rev-parse", "HEAD"]).unwrap()).unwrap();
            let sub = format!("160000,{oid},sub");
            git(&top, &["update-index", "--add", "--cacheinfo", &sub]).unwrap();
            let got = read(&top);
            assert_eq!(got, said(&top), "{name}: submodule");
            assert!(got.iter().any(|e| e.contains(" 160000 ")));
            git(&top, &["update-index", "--force-remove", "sub"]).unwrap();
            git(&top, &["update-index", "--split-index"]).unwrap();
            write(&top, "a.txt", "changed");
            git(&top, &["add", "a.txt"]).unwrap();
            assert!(std::fs::read_dir(top.join(".git")).unwrap().any(|f| {
                f.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("sharedindex.")
            }));
            assert_eq!(read(&top), said(&top), "{name}: split index");
            git(&top, &["update-index", "--no-split-index"]).unwrap();
            // A conflict: the same file changed on two branches.
            git(&top, &["checkout", "-q", "-b", "other", "HEAD"]).unwrap();
            write(&top, "a.txt", "other");
            git(&top, &["commit", "-qam", "other"]).unwrap();
            git(&top, &["checkout", "-q", "main"]).unwrap();
            write(&top, "a.txt", "main");
            git(&top, &["commit", "-qam", "main"]).unwrap();
            let _ = git(&top, &["merge", "-q", "other"]);
            let got = read(&top);
            assert_eq!(got, said(&top), "{name}: conflict");
            assert!(got.iter().any(|e| e.starts_with("M ")));
        }
    }

    /// The checksum at the end of the index file is not checked, as git does
    /// not: a damaged one still reads, and does not send the read to git.
    #[test]
    fn a_bad_checksum_is_read_as_git_reads_it() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top, &[]);
        for f in ["a.txt", "d/b.txt"] {
            write(&top, f, f);
        }
        git(&top, &["add", "."]).unwrap();
        git(&top, &["commit", "-q", "-m", "one"]).unwrap();
        let path = top.join(".git/index");
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read(&top).len(), 2);
        assert_eq!(read(&top), said(&top));
    }

    /// An unmerged entry is `M` even when its skip-worktree flag is set (git
    /// clears the flag on a conflict, so only a hand-made index has both).
    #[test]
    fn an_unmerged_entry_with_skip_worktree_is_still_unmerged() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top, &[]);
        write(&top, "a.txt", "a");
        write(&top, "b.txt", "b");
        git(&top, &["add", "."]).unwrap();
        git(&top, &["commit", "-q", "-m", "one"]).unwrap();
        git(&top, &["checkout", "-q", "-b", "other"]).unwrap();
        write(&top, "a.txt", "other");
        git(&top, &["commit", "-qam", "other"]).unwrap();
        git(&top, &["checkout", "-q", "main"]).unwrap();
        write(&top, "a.txt", "main");
        git(&top, &["commit", "-qam", "main"]).unwrap();
        let _ = git(&top, &["merge", "-q", "other"]);
        // An extended entry makes the index version 3, which holds the flag.
        git(&top, &["update-index", "--skip-worktree", "b.txt"]).unwrap();
        // Set the skip-worktree flag on the stage-2 entry of a.txt.
        let repo = Repo::discover(&top).unwrap();
        let mut index = repo.read_index().unwrap();
        for e in index.entries_mut() {
            if e.flags.stage_raw() == 2 {
                e.flags |=
                    gix_index::entry::Flags::SKIP_WORKTREE | gix_index::entry::Flags::EXTENDED;
            }
        }
        let mut out = Vec::new();
        index
            .write_to(&mut out, gix_index::write::Options::default())
            .unwrap();
        std::fs::write(top.join(".git/index"), out).unwrap();
        let got = read(&top);
        assert!(
            got.iter()
                .any(|e| e.starts_with("M ") && e.ends_with(" a.txt")),
            "{got:?}"
        );
        assert_eq!(got, said(&top));
    }

    /// A sparse index, read while `core.sparseCheckout` is false, lists the
    /// files below each directory entry, as git does: the entry itself is not
    /// counted as one hidden file.
    #[test]
    fn a_sparse_index_with_no_sparse_checkout_lists_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top, &[]);
        for f in ["a.txt", "d/b.txt", "e/c.txt", "e/c2.txt"] {
            write(&top, f, f);
        }
        git(&top, &["add", "."]).unwrap();
        git(&top, &["commit", "-q", "-m", "one"]).unwrap();
        if git(
            &top,
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        )
        .is_err()
        {
            return;
        }
        git(&top, &["sparse-checkout", "set", "d"]).unwrap();
        git(
            &top,
            &["config", "--worktree", "core.sparseCheckout", "false"],
        )
        .unwrap();
        let got = read_by_git(&top);
        assert_eq!(got, said(&top));
        assert!(got.iter().any(|e| e.ends_with(" e/c2.txt")));
    }

    /// A sparse index (directories as entries) lists directory entries as
    /// hidden, as git expands them skip-worktree.
    #[test]
    fn a_sparse_index_hides_its_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top, &[]);
        for f in ["a.txt", "d/b.txt", "e/c.txt"] {
            write(&top, f, f);
        }
        git(&top, &["add", "."]).unwrap();
        git(&top, &["commit", "-q", "-m", "one"]).unwrap();
        if git(
            &top,
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        )
        .is_err()
        {
            return;
        }
        git(&top, &["sparse-checkout", "set", "d"]).unwrap();
        let repo = Repo::discover(&top).unwrap();
        let mut hidden = 0;
        let mut ours = Vec::new();
        repo.tracked(|e| {
            hidden += usize::from(e.hidden());
            let path = String::from_utf8_lossy(e.path);
            ours.push(format!("{} {} {} {path}", e.tag as char, e.mode, e.oid));
            Ok(())
        })
        .unwrap();
        let theirs = said(&top);
        assert_eq!(ours, theirs);
        assert!(hidden > 0 && theirs.iter().any(|e| e.starts_with("S ")));
    }

    /// With `core.sparseCheckout` on, git clears skip-worktree on a file
    /// that the work tree holds and lists it `H`; the index file still has
    /// the flag, so the read is left to git.
    #[test]
    fn a_skip_worktree_file_on_disk_is_listed_as_git_does() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top, &[]);
        for f in ["a.txt", "b.txt"] {
            write(&top, f, f);
        }
        git(&top, &["add", "."]).unwrap();
        git(&top, &["commit", "-q", "-m", "one"]).unwrap();
        git(&top, &["config", "core.sparseCheckout", "true"]).unwrap();
        git(&top, &["update-index", "--skip-worktree", "a.txt"]).unwrap();
        let got = read_by_git(&top);
        assert_eq!(got, said(&top));
        assert!(got.iter().all(|e| e.starts_with("H ")), "{got:?}");
    }
}
