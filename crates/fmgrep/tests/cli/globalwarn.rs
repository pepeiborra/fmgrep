//! The global git excludes file and the warnings about it. Each test has a
//! sandbox of its own, so the file is the one the test writes: never the
//! developer's.

use std::path::{Path, PathBuf};

use crate::git::Sandbox;

/// A repository of `files` in the sandbox, with `global` as git's global excludes file
/// (none when `None`). `fmgrep index` is run in it: the build's stderr.
fn built(s: &Sandbox, files: &[(&str, &str)], global: Option<&str>) -> (PathBuf, String) {
    let tree = s.path("tree");
    std::fs::create_dir_all(&tree).unwrap();
    // git reads its global excludes file only inside a repository.
    s.git(&tree, &["init", "-q", "-b", "main"]);
    s.write(&tree, files);
    if let Some(rules) = global {
        s.write(&s.path("config"), &[("git/ignore", rules)]);
    }
    let out = s.run(&tree, &["index"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "index: {stderr}");
    (tree, stderr)
}

fn indexed(s: &Sandbox, tree: &Path) -> String {
    let out = s.run(tree, &["-l", "printk"]);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "", "a search warns");
    String::from_utf8(out.stdout).unwrap()
}

const FILES: [(&str, &str); 5] = [
    ("keep.c", "printk keep\n"),
    ("out/a.o", "printk a\n"),
    ("out/b.o", "printk b\n"),
    ("sub/out/c.o", "printk c\n"),
    ("x.tmp", "printk x\n"),
];

/// The figure counts the entries the file hides, a folder as one, and one
/// path is named; the index holds what it held without the warning.
#[test]
fn the_index_says_what_the_global_excludes_file_hides() {
    let s = Sandbox::new();
    let (tree, err) = built(&s, &FILES, Some("/out/\n*.tmp\n"));
    let file = s.path("config/git/ignore");
    assert_eq!(
        err.lines()
            .filter(|l| l.starts_with("warning:"))
            .collect::<Vec<_>>(),
        [format!(
            "warning: the global excludes file {} hides 2 entries from the index, such as out/",
            file.display()
        )],
        "{err}"
    );
    assert_eq!(indexed(&s, &tree), "keep.c\nsub/out/c.o\n");
}

/// A name that holds a newline cannot start a warning line of its own.
#[cfg(unix)]
#[test]
fn a_hidden_name_with_a_newline_stays_on_the_line_of_its_warning() {
    let s = Sandbox::new();
    let (_, err) = built(
        &s,
        &[("keep.c", "printk\n"), ("a\nwarning: fake.tmp", "printk\n")],
        Some("*.tmp\n"),
    );
    let warnings: Vec<_> = err.lines().filter(|l| l.starts_with("warning:")).collect();
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(
        warnings[0].ends_with("hides 1 entry from the index, such as a\\nwarning: fake.tmp"),
        "{err}"
    );
}

/// A name, the global file's text, and the files added to `FILES`.
type Case<'a> = (&'a str, Option<&'a str>, &'a [(&'a str, &'a str)]);

/// Nothing is said when the file hides nothing, when it is empty or only
/// comments, when a rule of the tree brings the files back, and when it hides
/// a hidden folder, which the walk never enters.
#[test]
fn the_index_says_nothing_when_the_global_excludes_file_hides_nothing() {
    let cases: [Case; 6] = [
        ("no file", None, &[]),
        ("empty", Some(""), &[]),
        ("comments", Some("# out\n"), &[]),
        ("no match", Some("nothing.txt\n"), &[]),
        (
            "a rule of the tree wins",
            Some("*.tmp\n"),
            &[(".ignore", "!x.tmp\n")],
        ),
        (
            "a hidden folder",
            Some("**/.claude/settings.json\n"),
            &[(".claude/settings.json", "printk\n")],
        ),
    ];
    for (name, global, extra) in cases {
        let s = Sandbox::new();
        let files: Vec<_> = FILES.iter().chain(extra).copied().collect();
        let (_, err) = built(&s, &files, global);
        assert!(!err.contains("global excludes file"), "{name}: {err}");
    }
}

/// With a `!` rule in the file, the walk does not say which rule hid a path:
/// no figure, and the index is the same.
#[test]
fn a_negation_in_the_global_excludes_file_keeps_the_index_and_says_nothing() {
    let s = Sandbox::new();
    let (tree, err) = built(&s, &FILES, Some("*.tmp\n/out/\n!sub/out/\n"));
    assert!(!err.contains("global excludes file"), "{err}");
    assert_eq!(indexed(&s, &tree), "keep.c\nsub/out/c.o\n");
}

/// The directory `index --output` writes to is never indexed, so a rule that
/// matches it hides nothing.
#[test]
fn an_index_output_directory_is_not_counted_as_hidden() {
    let s = Sandbox::new();
    let tree = s.repo("tree", &[("keep.c", "printk\n")]);
    s.write(&s.path("config"), &[("git/ignore", "/output/\n")]);
    let out = s.run(&tree, &["index", "--output", "output"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("global excludes file"), "{err}");
}

/// The walk indexes no symlink, so a rule that matches one hides nothing.
#[cfg(unix)]
#[test]
fn a_symlink_is_not_counted_as_hidden() {
    let s = Sandbox::new();
    let tree = s.repo("tree", &[("keep.c", "printk\n")]);
    std::os::unix::fs::symlink("keep.c", tree.join("link.c")).unwrap();
    s.write(&s.path("config"), &[("git/ignore", "/link.c\n")]);
    let out = s.run(&tree, &["index"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("global excludes file"), "{err}");
}
