use std::time::{Duration, UNIX_EPOCH};

use super::*;

fn at(secs: i64) -> Stamp {
    Stamp {
        len: 64,
        mtime_ns: secs * 1_000_000_000,
    }
}

/// Every row of `t`: path and stamp.
fn rows(t: &Table) -> Vec<(String, Stamp)> {
    (0..t.len())
        .map(|i| (t.path(i).unwrap().to_owned(), t.stamp(i).unwrap()))
        .collect()
}

fn owned(rows: &[(&str, Stamp)]) -> Vec<(String, Stamp)> {
    rows.iter().map(|&(p, s)| (p.to_owned(), s)).collect()
}

#[test]
fn walk_record_round_trips_and_racy_or_unstatted_dirs_never_match() {
    let tmp = tempfile::tempdir().unwrap();
    let walk = WalkNotes {
        dirs: vec![
            (String::new(), Some(at(1000))),
            ("a".into(), Some(at(2000))),
            ("a/b".into(), None),
            ("c".into(), Some(at(9_999))),
            ("d".into(), Some(at(3000))),
            ("d".into(), Some(at(3000))),
            ("e".into(), Some(at(20_000))),
        ],
        ignores: vec![
            ("../.gitignore".into(), None),
            (".gitignore".into(), Some(at(1000))),
            ("a/.ignore".into(), Some(at(20_000))),
            ("a/b/.ignore".into(), Some(at(1000))),
            ("a/c/.git/info/exclude".into(), Some(at(1000))),
        ],
        skipped: Vec::new(),
    };
    write_walk(
        tmp.path(),
        tmp.path(),
        &walk,
        UNIX_EPOCH + Duration::from_secs(10_000),
    )
    .unwrap();
    let recorded = Recorded::open(tmp.path()).unwrap().expect("written");
    let dirs = [
        ("", at(1000)),
        ("a", at(2000)),
        ("a/b", UNKNOWN),
        ("c", UNKNOWN),
        ("d", UNKNOWN),
        ("e", UNKNOWN),
    ];
    assert_eq!(rows(&recorded.dirs), owned(&dirs));
    let parents: Vec<_> = (0..6).map(|i| recorded.dirs.parent(i).unwrap()).collect();
    assert_eq!(
        parents,
        [None, Some(0), Some(1), Some(0), Some(0), Some(0)],
        "a parent is its row, the root has none"
    );
    // The always-checked run, then the rest, each ascending.
    let ignores = [
        ("../.gitignore", ABSENT),
        (".gitignore", at(1000)),
        ("a/.ignore", UNKNOWN),
        ("a/c/.git/info/exclude", at(1000)),
        ("a/b/.ignore", at(1000)),
    ];
    assert_eq!(rows(&recorded.ignores), owned(&ignores));
    assert_eq!(recorded.ignores.always, 4);
    assert!(recorded.is_dir("a/b").unwrap() && recorded.is_dir("").unwrap());
    assert!(!recorded.is_dir("a/x.bin").unwrap());
    assert!(
        recorded.is_ignore("a/b/.ignore").unwrap() && recorded.is_ignore(".gitignore").unwrap()
    );
    assert!(!recorded.is_ignore("a/b/.gitignore").unwrap());
}

/// The bytes of a table of `rows`: path, stamp and parent.
fn table_bytes(magic: &[u8; 8], always: Option<u64>, rows: &[(&[u8], Stamp, u32)]) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
    out.extend(always.iter().flat_map(|n| n.to_le_bytes()));
    for (_, stamp, parent) in rows {
        out.extend_from_slice(&stamp.len.to_le_bytes());
        out.extend_from_slice(&stamp.mtime_ns.to_le_bytes());
        if always.is_none() {
            out.extend_from_slice(&parent.to_le_bytes());
        }
    }
    let mut end = 0u64;
    for (rel, _, _) in rows {
        end += rel.len() as u64;
        out.extend_from_slice(&end.to_le_bytes());
    }
    for (rel, _, _) in rows {
        out.extend_from_slice(rel);
    }
    out
}

fn dirs_bytes(rows: &[(&[u8], Stamp, u32)]) -> Vec<u8> {
    table_bytes(DIRS_MAGIC, None, rows)
}

fn root_row() -> (&'static [u8], Stamp, u32) {
    (b"", at(1), NO_PARENT)
}

fn open_dirs(dir: &Path, bytes: &[u8]) -> Result<Option<Recorded>, String> {
    std::fs::write(dir.join(DIRS_STAMPS), bytes).unwrap();
    Recorded::open(dir)
}

#[test]
fn malformed_table_is_refused_and_absent_or_foreign_one_is_none() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (root, a, b) = (root_row(), (&b"a"[..], at(1), 0), (&b"b"[..], at(1), 0));
    let good = dirs_bytes(&[root, a, b]);
    let mut huge = good.clone();
    huge[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    let mut root_parent = good.clone();
    root_parent[16 + 16..16 + 20].copy_from_slice(&0u32.to_le_bytes());
    for (why, bytes) in [
        ("truncated", good[..good.len() - 1].to_vec()),
        ("truncated head", good[..12].to_vec()),
        ("short magic", DIRS_MAGIC[..5].to_vec()),
        ("padded", [&good[..], b"x"].concat()),
        ("more rows than bytes", huge),
        ("no root", dirs_bytes(&[a, b])),
        ("root with a parent", root_parent),
        ("empty", dirs_bytes(&[])),
    ] {
        let err = open_dirs(dir, &bytes)
            .err()
            .unwrap_or_else(|| panic!("{why} must be refused"));
        assert!(
            err.contains(DIRS_STAMPS) && err.contains("tampered"),
            "{why}: {err}"
        );
    }
    assert!(
        open_dirs(dir, &good).unwrap().is_none(),
        "no ignores.stamps"
    );
    let ignores =
        |always, rows: &[(&[u8], Stamp, u32)]| table_bytes(IGNORES_MAGIC, Some(always), rows);
    let one = (&b".gitignore"[..], ABSENT, 0);
    for (why, bytes) in [
        ("truncated", ignores(1, &[one])[..40].to_vec()),
        ("always past the rows", ignores(2, &[one])),
    ] {
        std::fs::write(dir.join(IGNORES_STAMPS), bytes).unwrap();
        let err = Recorded::open(dir).err().unwrap_or_else(|| panic!("{why}"));
        assert!(
            err.contains(IGNORES_STAMPS) && err.contains("tampered"),
            "{why}: {err}"
        );
    }
    // The layout of an index before this one: absent, so the tree is walked.
    let mut old = ignores(1, &[one]);
    old[7] = 1;
    std::fs::write(dir.join(IGNORES_STAMPS), old).unwrap();
    assert!(
        Recorded::open(dir).unwrap().is_none(),
        "ignores.stamps of version 1"
    );
    std::fs::write(dir.join(IGNORES_STAMPS), ignores(1, &[one])).unwrap();
    assert!(Recorded::open(dir).unwrap().is_some());
    let mut old = good.clone();
    old[7] = 1;
    assert!(
        open_dirs(dir, &old).unwrap().is_none(),
        "dirs.stamps of version 1"
    );
    std::fs::remove_file(dir.join(DIRS_STAMPS)).unwrap();
    assert!(Recorded::open(dir).unwrap().is_none(), "no dirs.stamps");
}

#[test]
fn a_damaged_path_or_parent_fails_only_the_reads_that_touch_it() {
    let tmp = tempfile::tempdir().unwrap();
    let rows = [
        root_row(),
        (&b"a"[..], at(1), 0),
        (&b"b"[..], at(1), 7),
        (&b"c\xFF"[..], at(1), 0),
        (&b"d"[..], at(1), NO_PARENT),
    ];
    let recorded = open_dirs(tmp.path(), &dirs_bytes(&rows)).unwrap();
    let ignores = table_bytes(IGNORES_MAGIC, Some(0), &[]);
    std::fs::write(tmp.path().join(IGNORES_STAMPS), ignores).unwrap();
    let recorded = Recorded::open(tmp.path()).unwrap().or(recorded).unwrap();
    assert_eq!(recorded.is_dir("a"), Ok(true));
    let err = recorded.is_dir("c").unwrap_err();
    assert!(err.contains("not UTF-8") && err.contains("re-run"), "{err}");
    assert!(recorded.dirs.parent(1).is_ok());
    let err = recorded.dirs.parent(2).unwrap_err();
    assert!(
        err.contains("invalid parent") && err.contains("row 2"),
        "{err}"
    );
    assert!(
        recorded.dirs.parent(4).is_err(),
        "only the root has no parent"
    );
    assert!(recorded.dirs.stamp(5).unwrap_err().contains("no row 5"));
}

/// `child_dirs` over rows out of order names `dirs.stamps` in its refusal.
#[test]
fn child_dirs_out_of_order_names_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let rows = [
        root_row(),
        (&b"q"[..], at(1), 0),
        (&b"z"[..], at(1), 0),
        (&b"a/b"[..], at(1), 0),
        (&b"a"[..], at(1), 0),
    ];
    let ignores = table_bytes(IGNORES_MAGIC, Some(0), &[]);
    std::fs::write(tmp.path().join(IGNORES_STAMPS), ignores).unwrap();
    let recorded = open_dirs(tmp.path(), &dirs_bytes(&rows)).unwrap().unwrap();
    let err = recorded.child_dirs("").unwrap_err();
    assert!(
        err.contains(DIRS_STAMPS) && err.contains("is not ascending"),
        "{err}"
    );
}

/// Rows out of order are refused where every path is read, as 0.2.0 refused
/// them: the binary searches would miss rows, and a walk would trust them.
#[test]
fn dirs_out_of_order_are_refused_by_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let rows = [root_row(), (&b"b"[..], at(1), 0), (&b"a"[..], at(1), 0)];
    let ignores = table_bytes(IGNORES_MAGIC, Some(0), &[]);
    std::fs::write(tmp.path().join(IGNORES_STAMPS), ignores).unwrap();
    let recorded = open_dirs(tmp.path(), &dirs_bytes(&rows)).unwrap().unwrap();
    let err = recorded.changes(tmp.path(), &|_| false).unwrap_err();
    assert!(
        err.contains(DIRS_STAMPS) && err.contains("is not ascending") && err.contains("re-run"),
        "{err}"
    );
    let good = [root_row(), (&b"a"[..], at(1), 0), (&b"b"[..], at(1), 0)];
    let recorded = open_dirs(tmp.path(), &dirs_bytes(&good)).unwrap().unwrap();
    assert!(recorded.changes(tmp.path(), &|_| false).is_ok());
}

/// A global excludes file given as a relative path with a slash is outside
/// every directory's rules: watchman never reports it as one, so it is
/// checked at every load, as 0.2.0 stat'ed every row.
#[test]
fn a_relative_excludes_file_with_a_slash_is_always_checked() {
    let root = Path::new("/nonexistent/root");
    assert!(always(root, "conf/ignore", at(1)));
    assert!(always(root, "ignore", at(1)));
    assert!(!always(root, "a/.ignore", at(1)));
    assert!(!always(root, "a/b/.gitignore", at(1)));
}

/// A count that leaves an always-checked row out of the run is refused: a
/// replay checks only the rows of the run and those watchman reports, so an
/// ignore file outside the tree would never be looked at again.
#[test]
fn a_lowered_always_count_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join(DIRS_STAMPS), dirs_bytes(&[root_row()])).unwrap();
    let ignores = |always, rows: &[(&[u8], Stamp, u32)]| {
        std::fs::write(
            dir.join(IGNORES_STAMPS),
            table_bytes(IGNORES_MAGIC, Some(always), rows),
        )
        .unwrap();
        Recorded::open(dir)
    };
    let rest = (&b"a/.ignore"[..], at(1), 0);
    for (why, row) in [
        ("outside the tree", (&b"../.ignore"[..], at(1), 0)),
        ("absolute", (&b"/etc/ignore"[..], at(1), 0)),
        ("in the root", (&b".gitignore"[..], at(1), 0)),
        ("an exclude file", (&b"a/.git/info/exclude"[..], at(1), 0)),
        ("racy", (&b"a/.rgignore"[..], UNKNOWN, 0)),
    ] {
        let err = ignores(0, &[row, rest])
            .err()
            .unwrap_or_else(|| panic!("{why}"));
        assert!(
            err.contains(IGNORES_STAMPS) && err.contains("fewer always-checked rows"),
            "{why}: {err}"
        );
        assert!(ignores(1, &[row, rest]).unwrap().is_some(), "{why}");
    }
    assert!(ignores(0, &[rest]).unwrap().is_some(), "a rest row only");
}

/// A parent below the row that is not the row's directory is refused, as one
/// at or above the row is: a walk that trusts it would count the directory
/// as not reached and skip its new files.
#[test]
fn a_parent_that_is_not_the_rows_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let rows = [
        root_row(),
        (&b"a"[..], at(1), 0),
        (&b"a/b"[..], at(1), 1),
        (&b"c"[..], at(1), 1),
        (&b"d"[..], at(1), 2),
    ];
    let ignores = table_bytes(IGNORES_MAGIC, Some(0), &[]);
    std::fs::write(tmp.path().join(IGNORES_STAMPS), ignores).unwrap();
    let recorded = open_dirs(tmp.path(), &dirs_bytes(&rows)).unwrap().unwrap();
    assert_eq!(recorded.dirs.parent(1), Ok(Some(0)));
    assert_eq!(recorded.dirs.parent(2), Ok(Some(1)));
    for row in [3, 4] {
        let err = recorded.dirs.parent(row).unwrap_err();
        assert!(
            err.contains("invalid parent") && err.contains(&format!("row {row}")),
            "{err}"
        );
    }
}

/// `<tmp>/outer/root` holding `files`, backdated, recorded as `index` records it.
#[cfg(unix)]
fn recorded_tree(tmp: &Path, files: &[&str]) -> (PathBuf, Recorded) {
    let root = tmp.join("outer/root");
    for rel in files {
        std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
        std::fs::write(root.join(rel), b"x\n").unwrap();
    }
    crate::tests::support::backdate(&tmp.join("outer"));
    let walk = crate::for_each_index_doc(&root, None, |_, _, _, _| Ok(())).unwrap();
    write_walk(tmp, &root, &walk, std::time::SystemTime::now()).unwrap();
    (root, Recorded::open(tmp).unwrap().unwrap())
}

#[cfg(unix)]
#[test]
fn ignore_scopes_name_the_dir_of_a_moved_row_and_the_root_above_it() {
    let tmp = tempfile::tempdir().unwrap();
    let files = [
        "a.c",
        ".gitignore",
        "sub/.ignore",
        "a/b/.rgignore",
        "a/b/c.c",
    ];
    let (root, recorded) = recorded_tree(tmp.path(), &files);
    let scopes = || {
        let got = recorded.ignore_scopes(&root, &[], None).unwrap();
        (got.scopes, got.moved)
    };
    let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(scopes(), (vec![], vec![]));
    std::fs::write(root.join("sub/.ignore"), b"x\ny\n").unwrap();
    assert_eq!(scopes(), (names(&["sub"]), names(&["sub/.ignore"])));
    std::fs::remove_file(root.join("a/b/.rgignore")).unwrap();
    let both = names(&["a/b/.rgignore", "sub/.ignore"]);
    assert_eq!(scopes(), (names(&["a/b", "sub"]), both));
    std::fs::write(root.join("../.ignore"), b"*.c\n").unwrap();
    let all = names(&["../.ignore", "a/b/.rgignore", "sub/.ignore"]);
    assert_eq!(scopes(), (vec![String::new()], all));
}

/// A row `../.gitignore` of a root reached through a symlink is the file
/// beside the root as its path says, not the one beside what it points to.
#[cfg(unix)]
#[test]
fn a_row_above_a_symlinked_root_is_stat_ed_through_the_lexical_parent() {
    let tmp = tempfile::tempdir().unwrap();
    let (lex, phys) = (tmp.path().join("lex"), tmp.path().join("phys"));
    std::fs::create_dir_all(&lex).unwrap();
    std::fs::create_dir_all(phys.join("sub")).unwrap();
    std::os::unix::fs::symlink(phys.join("sub"), lex.join("root")).unwrap();
    std::fs::write(lex.join(".gitignore"), b"x\n").unwrap();
    std::fs::write(phys.join(".gitignore"), b"a longer file\n").unwrap();
    let tree = Root::open(&lex.join("root"));
    let want = crate::walk::stamp(&lex.join(".gitignore"));
    assert!(want.is_some());
    assert_ne!(want, crate::walk::stamp(&phys.join(".gitignore")));
    assert_eq!(stat_ignore(&tree, "../.gitignore"), want);
}

#[test]
fn direct_skips_each_subdirectory_run() {
    let paths = ["a", "a-b", "a.c", "a/b", "a/b/c", "a/d", "a0", "b"];
    let seek = |k: &str| Ok(paths.partition_point(|p| *p < k));
    let at = |dir| -> Vec<&str> {
        let ids = direct(dir, paths.len(), |i| Ok(paths[i]), seek).unwrap();
        ids.into_iter().map(|i| paths[i]).collect()
    };
    assert_eq!(at(""), ["a", "a-b", "a.c", "a0", "b"]);
    assert_eq!(at("a"), ["a/b", "a/d"]);
    assert_eq!(at("a/b"), ["a/b/c"]);
    assert!(at("z").is_empty());
    // A seek that does not advance would loop for ever: it is an error.
    let stuck = direct("a", paths.len(), |i| Ok(paths[i]), |_| Ok(3));
    let err = stuck.unwrap_err();
    assert!(
        err.contains("manifest.bin") && err.contains("not ascending"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn child_dirs_are_the_recorded_dirs_one_level_down() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, recorded) = recorded_tree(tmp.path(), &["a.c", "c/d.c", "c/e/f.c", "c-x/g.c"]);
    let names = |rel| -> Vec<&str> {
        let dirs = recorded.child_dirs(rel).unwrap();
        dirs.into_iter().map(|(p, _)| p).collect()
    };
    assert_eq!(names(""), ["c", "c-x"]);
    assert_eq!(names("c"), ["c/e"]);
    assert!(names("c/e").is_empty());
}

#[cfg(unix)]
#[test]
fn a_new_ignore_file_in_a_changed_dir_is_a_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, recorded) = recorded_tree(tmp.path(), &["a.c", "c/d.c", "e/f.c"]);
    std::fs::write(root.join("c/.gitignore"), b"d.c\n").unwrap();
    std::fs::write(root.join("e/g.c"), b"x\n").unwrap();
    let changed = recorded.changes(&root, &|_| false).unwrap();
    assert_eq!(changed, [root.join("c"), root.join("e")]);
    let got = recorded.ignore_scopes(&root, &changed, None).unwrap();
    assert_eq!(
        (got.scopes, got.found, got.moved),
        (
            vec!["c".to_owned()],
            vec!["c/.gitignore".to_owned()],
            vec![]
        )
    );
    let none = recorded.ignore_scopes(&root, &[], None).unwrap();
    assert!(none.scopes.is_empty(), "only a changed dir is checked");
}
