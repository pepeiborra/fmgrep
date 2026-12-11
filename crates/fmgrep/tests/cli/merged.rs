//! A search from a checkout of the served commit that the developer
//! changed: the client searches the files that differ, the server the
//! rest, and the output is what a local index of the checkout prints.

use std::path::Path;

use crate::git::Sandbox;
use crate::remote::{Remote, stderr, stdout};

const FILES: [(&str, &str); 8] = [
    (".gitignore", "*.log\n"),
    (".hidden.c", "printk hidden\n"),
    ("a.c", "printk a\nother\n"),
    ("bin.dat", "printk\0binary\n"),
    ("dir/b.c", "printk b\nother b\n"),
    ("dir/sub/c.h", "printk c\nPrintK C\n"),
    ("e.c", "printk e printk\n"),
    ("z.c", "zzz other\n"),
];

/// The client's checkout back at the served commit, with nothing else. A
/// second reset restores what the clean removed: the first one leaves a
/// symlink that stands in place of a tracked directory, and the clean
/// deletes it.
fn reset(r: &Remote) {
    let c = &r.client;
    r.s.git(c, &["reset", "-q", "--hard", &r.commit]);
    r.s.git(c, &["clean", "-q", "-f", "-d", "-x"]);
    r.s.git(c, &["reset", "-q", "--hard", &r.commit]);
}

type Change = fn(&Remote, &Path);

/// An attributes file's text, the git settings of the clone, the attribute named.
type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

/// Each kind of uncommitted change, alone, searched through the server and
/// by a local index of the checkout: the same output.
#[test]
fn each_uncommitted_change_answers_as_a_local_index() {
    let r = Remote::new(&FILES);
    let cases: [(&str, Change); 18] = [
        ("match added", |r, c| r.s.write(c, &[("z.c", "printk z\n")])),
        ("match removed", |r, c| r.s.write(c, &[("a.c", "none\n")])),
        ("deleted", |_, c| {
            std::fs::remove_file(c.join("dir/b.c")).unwrap()
        }),
        ("staged deletion", |r, c| {
            r.s.git(c, &["rm", "-q", "e.c"]);
        }),
        ("untracked", |r, c| {
            r.s.write(c, &[("dir/n.c", "printk n\n")])
        }),
        ("untracked dir", |r, c| {
            r.s.write(c, &[("new/x.c", "printk x\n"), ("new/y/z.c", "printk z\n")])
        }),
        ("untracked dir with its .gitignore", |r, c| {
            r.s.write(
                c,
                &[
                    ("new/.gitignore", "skip.c\n"),
                    ("new/skip.c", "printk s\n"),
                    ("new/k.c", "printk k\n"),
                ],
            )
        }),
        ("staged new", |r, c| {
            r.s.write(c, &[("b2.c", "printk b2\n")]);
            r.s.git(c, &["add", "b2.c"]);
        }),
        ("renamed", |r, c| {
            r.s.git(c, &["mv", "a.c", "dir/a2.c"]);
        }),
        ("turned binary", |r, c| {
            r.s.write(c, &[("e.c", "printk\0now\n")])
        }),
        ("turned text", |r, c| {
            r.s.write(c, &[("bin.dat", "printk text\n")])
        }),
        ("a symlink in place of a file", |_, c| {
            std::fs::remove_file(c.join("a.c")).unwrap();
            std::os::unix::fs::symlink("e.c", c.join("a.c")).unwrap();
        }),
        ("a symlink in place of a directory", |_, c| {
            std::fs::rename(c.join("dir/sub"), c.join("sub.real")).unwrap();
            std::os::unix::fs::symlink("../sub.real", c.join("dir/sub")).unwrap();
        }),
        (
            "a symlink to a directory moved out of the checkout",
            |r, c| {
                let away = r.s.path("away");
                let _ = std::fs::remove_dir_all(&away);
                std::fs::rename(c.join("dir/sub"), &away).unwrap();
                std::os::unix::fs::symlink(&away, c.join("dir/sub")).unwrap();
            },
        ),
        ("a directory in place of a file", |r, c| {
            std::fs::remove_file(c.join("z.c")).unwrap();
            r.s.write(c, &[("z.c/inner.c", "printk inner\n")]);
        }),
        ("mode only", |r, c| {
            r.s.git(c, &["update-index", "--chmod=+x", "e.c"]);
            let path = c.join("e.c");
            let mut mode = std::fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
            std::fs::set_permissions(&path, mode).unwrap();
        }),
        ("a hidden file edited", |r, c| {
            r.s.write(c, &[(".hidden.c", "printk more\n")])
        }),
        ("an ignored file added", |r, c| {
            r.s.write(c, &[("x.log", "printk log\n")])
        }),
    ];
    for (name, change) in cases {
        reset(&r);
        change(&r, &r.client);
        for args in [
            &["printk"][..],
            &["-c", "printk"],
            &["--json", "--matches", "printk"],
        ] {
            r.same("", args);
        }
        let _ = name;
    }
}

/// A file that two PATHs reach prints once for each, as in rg, whether the
/// server or the client searches it: `dir/b.c` is given alone and inside
/// `dir`. The expected lines are what rg 15.2.0 prints, sorted by path.
#[test]
fn a_file_that_two_paths_reach_prints_once_for_each() {
    let r = Remote::new(&FILES);
    let cases: [(&str, Change, &str); 3] = [
        ("served and unchanged", |_, _| {}, "printk b"),
        (
            "edited in a commit above the served one",
            |r, c| {
                r.s.write(c, &[("dir/b.c", "printk b changed\nother\n")]);
                r.s.commit(c, "above");
            },
            "printk b changed",
        ),
        (
            "edited and not committed",
            |r, c| r.s.write(c, &[("dir/b.c", "printk b changed\nother\n")]),
            "printk b changed",
        ),
    ];
    for (name, change, b) in cases {
        reset(&r);
        change(&r, &r.client);
        let paths = ["dir/b.c", "a.c", "dir"];
        let lines = |flags: &[&str]| {
            let args = [flags, &["printk"], &paths[..]].concat();
            r.same("", &args);
            stdout(&r.search(&r.client, &args))
        };
        assert_eq!(
            lines(&["-n"]),
            format!("a.c:1:printk a\ndir/b.c:1:{b}\ndir/b.c:1:{b}\ndir/sub/c.h:1:printk c\n"),
            "{name}"
        );
        assert_eq!(
            lines(&["-c"]),
            "a.c:1\ndir/b.c:1\ndir/b.c:1\ndir/sub/c.h:1\n",
            "{name}"
        );
        // rg searches four files: a.c, `dir/b.c` twice and `dir/sub/c.h`.
        let stats = lines(&["--stats"]);
        assert!(
            stats.contains("\n4 files contained matches\n"),
            "{name}: {stats}"
        );
        assert!(stats.contains("\n4 files searched\n"), "{name}: {stats}");
    }
}

/// A PATH the index skips is an error, through the server as in a local
/// index of the checkout: the server names what it lacks, and the client
/// drops the PATHs that hold one of its own files.
#[test]
fn a_path_the_index_skips_is_an_error_as_in_a_local_index() {
    let r = Remote::new(&FILES);
    type Named = (&'static str, &'static [&'static str]);
    let cases: [(Change, Named); 7] = [
        (
            |_, _| {},
            ("nothing changed", &[".hidden.c", "bin.dat", "a.c"]),
        ),
        (
            |r, c| r.s.write(c, &[("x.log", "printk log\n")]),
            ("an ignored file", &["x.log"]),
        ),
        (
            |r, c| r.s.write(c, &[("dir/n.c", "printk n\n")]),
            ("a new file", &["dir/n.c", "dir"]),
        ),
        (
            |r, c| r.s.write(c, &[("e.c", "printk\0now\n")]),
            ("turned binary", &["e.c", "dir"]),
        ),
        (
            |r, c| r.s.write(c, &[("bin.dat", "printk text\n")]),
            ("turned text", &["bin.dat"]),
        ),
        (
            |_, c| std::os::unix::fs::symlink("e.c", c.join("ln.c")).unwrap(),
            ("a symlink", &["ln.c", "e.c"]),
        ),
        (
            |_, c| std::fs::remove_file(c.join("dir/b.c")).unwrap(),
            ("deleted", &["dir/b.c", "dir/sub"]),
        ),
    ];
    for (change, (_name, paths)) in cases {
        reset(&r);
        change(&r, &r.client);
        for path in paths {
            r.same("", &["printk", path]);
            r.same("", &["-l", "printk", "a.c", path]);
        }
    }
}

/// A checkout whose HEAD moved from the served commit: commits on top, a
/// branch, a stash, a rebase, a merge conflict, HEAD behind the commit,
/// a soft reset. The paths where the two commits differ are searched
/// here too.
#[test]
fn a_checkout_whose_head_moved_answers_as_a_local_index() {
    let first = [
        (".gitignore", "*.log\n"),
        ("a.c", "printk old a\n"),
        ("old.c", "printk old\n"),
        ("z.c", "zzz other\n"),
    ];
    let r = Remote::after(&first, &FILES);
    let back = format!("{}~1", r.commit);
    let cases: [(&str, Change); 9] = [
        ("a commit on top", |r, c| {
            r.s.write(c, &[("a.c", "none\n"), ("dir/n.c", "printk n\n")]);
            r.s.commit(c, "top");
        }),
        ("commits on top", |r, c| {
            r.s.write(c, &[("z.c", "printk z\n")]);
            r.s.commit(c, "one");
            std::fs::remove_file(c.join("e.c")).unwrap();
            r.s.commit(c, "two");
            r.s.write(c, &[("dir/b.c", "uncommitted\n")]);
        }),
        ("another branch", |r, c| {
            r.s.git(c, &["checkout", "-q", "-b", "other"]);
            r.s.write(c, &[("a.c", "printk other branch\n")]);
            r.s.commit(c, "other");
        }),
        ("another branch and back", |r, c| {
            r.s.git(c, &["checkout", "-q", "-b", "other"]);
            r.s.write(c, &[("a.c", "printk other branch\n")]);
            r.s.commit(c, "other");
            r.s.git(c, &["checkout", "-q", "main"]);
        }),
        ("stash and pop", |r, c| {
            r.s.write(c, &[("a.c", "printk stashed\n")]);
            r.s.git(c, &["stash", "-q"]);
            r.s.write(c, &[("z.c", "printk between\n")]);
            r.s.git(c, &["stash", "pop", "-q"]);
        }),
        ("rebase", |r, c| {
            r.s.git(c, &["checkout", "-q", "-b", "base"]);
            r.s.write(c, &[("dir/sub/c.h", "printk rebased base\n")]);
            r.s.commit(c, "base");
            r.s.git(c, &["checkout", "-q", "main"]);
            r.s.write(c, &[("a.c", "printk mine\n")]);
            r.s.commit(c, "mine");
            r.s.git(c, &["rebase", "-q", "base"]);
        }),
        ("a merge conflict", |r, c| {
            r.s.git(c, &["checkout", "-q", "-b", "theirs"]);
            r.s.write(c, &[("a.c", "printk theirs\n")]);
            r.s.commit(c, "theirs");
            r.s.git(c, &["checkout", "-q", "main"]);
            r.s.write(c, &[("a.c", "printk ours\n")]);
            r.s.commit(c, "ours");
            let merged = r.s.git_output(c, &["merge", "-q", "theirs"]);
            assert!(!merged.status.success(), "a conflict");
        }),
        ("HEAD behind", |r, c| {
            let back = format!("{}~1", r.commit);
            r.s.git(c, &["checkout", "-q", &back]);
        }),
        ("a soft reset", |r, c| {
            let back = format!("{}~1", r.commit);
            r.s.git(c, &["reset", "-q", "--soft", &back]);
        }),
    ];
    let _ = back;
    for (name, change) in cases {
        reset(&r);
        r.s.git(&r.client, &["checkout", "-q", "-f", "main"]);
        for branch in ["other", "base", "theirs"] {
            let _ = r.s.git_output(&r.client, &["branch", "-q", "-D", branch]);
        }
        reset(&r);
        change(&r, &r.client);
        for args in [
            &["printk"][..],
            &["-l", "printk", "dir"],
            &["--json", "--matches", "printk"],
        ] {
            r.same("", args);
        }
        let _ = name;
    }
}

/// A partial clone (`--filter=blob:none`) of a later commit lacks the
/// served commit's blobs: the search answers as a local index of the
/// checkout, and no git that it runs fetches (git's trace2 log of every
/// git run holds no fetch).
#[test]
fn a_partial_clone_answers_and_fetches_nothing() {
    let mut r = Remote::new(&FILES);
    r.s.git(&r.origin, &["config", "uploadpack.allowFilter", "true"]);
    r.s.write(
        &r.origin,
        &[("a.c", "printk a2\n"), ("dir/n.c", "printk n\n")],
    );
    r.s.commit(&r.origin, "second");
    let url = format!("file://{}", r.origin.display());
    let clone = ["clone", "-q", "--filter=blob:none", &url, "partial"];
    r.s.git(r.s.tmp.path(), &clone);
    r.client = std::fs::canonicalize(r.s.path("partial")).unwrap();
    let missing = r.s.git(
        &r.client,
        &["rev-list", "--objects", "--missing=print", "--all"],
    );
    assert!(missing.lines().any(|l| l.starts_with('?')), "{missing}");
    r.s.write(&r.client, &[("e.c", "printk e edited\n")]);
    let log = r.s.path("trace2.json");
    let config = format!("[trace2]\n\teventTarget = {}\n", log.display());
    std::fs::write(r.s.global_config(), config).unwrap();
    for args in [&["printk"][..], &["-l", "printk", "dir"]] {
        r.same("", args);
    }
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        log.contains(r#""status""#),
        "the log holds the client's git runs"
    );
    assert!(!log.contains(r#""fetch""#), "{log}");
    // No `.gitattributes` differs: the check of the served commit's blobs runs
    // no `ls-tree`.
    assert!(!log.contains(r#""ls-tree""#), "{log}");
}

/// A partial clone of a later commit lacks the `.gitattributes` blob of the
/// served commit, which says `eol=crlf`: git reads a missing file as no
/// attributes, so the client falls back (as it does in a full clone) and
/// fetches nothing.
#[test]
fn a_partial_clone_without_the_served_attributes_falls_back() {
    for (dir, edit, shared) in [
        ("", false, false),
        ("", true, false),
        ("sub/", false, false),
        ("sub/", false, true),
    ] {
        let attrs = format!("{dir}.gitattributes");
        let a_txt = format!("{dir}a.txt");
        let files = [
            (attrs.as_str(), "*.txt eol=crlf\n"),
            (a_txt.as_str(), "printk a\n"),
        ];
        let mut r = Remote::built(&[], &files, |s, origin| {
            for p in ["a.txt", "sub/a.txt"] {
                if origin.join(p).exists() {
                    std::fs::remove_file(origin.join(p)).unwrap();
                    s.git(origin, &["checkout", "--", p]);
                }
            }
        });
        let blob = r.s.git(&r.origin, &["rev-parse", &format!("HEAD:{attrs}")]);
        r.s.git(&r.origin, &["config", "uploadpack.allowFilter", "true"]);
        if edit {
            r.s.write(&r.origin, &[(attrs.as_str(), "*.txt eol=lf\n")]);
        } else {
            std::fs::remove_file(r.origin.join(&attrs)).unwrap();
        }
        r.s.write(&r.origin, &[(a_txt.as_str(), "printk a\n")]);
        r.s.commit(&r.origin, "later");
        let url = format!("file://{}", r.origin.display());
        r.s.git(
            r.s.tmp.path(),
            &["clone", "-q", "--filter=blob:none", &url, "partial"],
        );
        r.client = std::fs::canonicalize(r.s.path("partial")).unwrap();
        let list = ["rev-list", "--objects", "--missing=print", "--all"];
        let missing = r.s.git(&r.client, &list);
        assert!(
            missing.contains(&format!("?{}", blob.trim_end())),
            "{missing}"
        );
        assert_eq!(std::fs::read(r.client.join(&a_txt)).unwrap(), b"printk a\n");
        if shared {
            // A checkout with no promisor settings of its own.
            let clone = ["clone", "-q", "--shared", "partial", "shared"];
            r.s.git(r.s.tmp.path(), &clone);
            r.client = std::fs::canonicalize(r.s.path("shared")).unwrap();
        }
        let out = r.search(&r.client, &["-l", r"\r"]);
        assert_eq!(stdout(&out), format!("{a_txt}\n"), "{dir} {edit} {shared}");
        let why = "cannot read the attributes of the served commit";
        let err = stderr(&out);
        assert!(err.contains(why), "{dir} {edit} {shared}: {err}");
        // It names the file and the way to fetch it.
        assert!(
            err.contains(&format!("{attrs} is not in this clone")),
            "{err}"
        );
        assert!(err.contains(&format!(":{attrs}`")), "{err}");
        if !shared {
            assert_eq!(r.s.git(&r.client, &list), missing);
        }
    }
}

/// A partial clone at the served commit holds its `.gitattributes` blob: with
/// that file deleted, the check finds the blob and the search merges.
#[test]
fn a_partial_clone_that_holds_the_served_attributes_merges() {
    let files = [
        (".gitattributes", "*.txt eol=lf\n"),
        ("a.txt", "printk a\n"),
    ];
    let mut r = Remote::built(&[], &files, |_, _| {});
    r.s.git(&r.origin, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", r.origin.display());
    let clone = ["clone", "-q", "--filter=blob:none", &url, "partial"];
    r.s.git(r.s.tmp.path(), &clone);
    r.client = std::fs::canonicalize(r.s.path("partial")).unwrap();
    std::fs::remove_file(r.client.join(".gitattributes")).unwrap();
    r.s.write(&r.client, &[("b.txt", "printk b\n")]);
    let out = r.search(&r.client, &["-l", "printk"]);
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    assert!(stdout(&out).contains("b.txt"), "{}", stdout(&out));
}

/// An ignore file that differs from the served commit: the client searches
/// the whole directory it governs, so files that it now hides or shows
/// print as a local index of the checkout would print them.
#[test]
fn a_changed_ignore_file_searches_its_whole_directory() {
    let files = [
        (".gitignore", "*.log\n"),
        ("a.c", "printk a\n"),
        ("dir/.gitignore", "*.tmp\n"),
        ("dir/.rgignore", "skip.c\n"),
        ("dir/b.c", "printk b\n"),
        ("dir/keep.h", "printk keep\n"),
        ("dir/sub/c.c", "printk c\n"),
        ("e.c", "printk e\n"),
    ];
    let r = Remote::new(&files);
    let cases: [(&str, Change); 5] = [
        ("an edited .gitignore below the top", |r, c| {
            r.s.write(
                c,
                &[
                    ("dir/.gitignore", "*.tmp\n*.h\n"),
                    ("dir/x.tmp", "printk tmp\n"),
                ],
            )
        }),
        ("a new untracked .ignore", |r, c| {
            r.s.write(
                c,
                &[("dir/sub/.ignore", "c.c\n"), ("dir/sub/d.c", "printk d\n")],
            )
        }),
        ("a deleted .rgignore", |r, c| {
            r.s.write(c, &[("dir/skip.c", "printk skip\n")]);
            r.s.git(c, &["rm", "-q", "dir/.rgignore"]);
        }),
        ("a .gitignore whose files are tracked", |r, c| {
            r.s.write(c, &[("dir/.gitignore", "*.c\n")])
        }),
        ("the top's .gitignore", |r, c| {
            r.s.write(
                c,
                &[(".gitignore", "*.log\ne.c\n"), ("new.log", "printk log\n")],
            )
        }),
    ];
    for (name, change) in cases {
        reset(&r);
        change(&r, &r.client);
        for args in [&["printk"][..], &["-l", "printk"], &["-c", "printk", "dir"]] {
            r.same("", args);
        }
        let _ = name;
    }
}

/// More files to search than a query may list, from a new directory and
/// then from a changed ignore file at the top that governs the whole
/// checkout: the server's answer alone, and the true reason. Nothing
/// else on stderr: the line that says git was asked would promise what
/// the reason takes back.
#[test]
fn past_the_limit_an_ignore_file_that_governs_it_is_the_reason() {
    let r = Remote::new(&FILES);
    let many: Vec<(String, String)> = (0..10_001)
        .map(|i| (format!("many/{i:05}.c"), "printk\n".to_owned()))
        .collect();
    let many: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    r.s.write(&r.client, &many);
    let served = "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n";
    let short = &r.commit[..7];
    let out = r.search(&r.client, &["-l", "printk"]);
    let why = format!("more than 10000 files differ from the served commit {short}");
    assert_eq!(stderr(&out), crate::remote::ignored(&why));
    assert_eq!(stdout(&out), served);
    r.s.write(&r.client, &[(".gitignore", "*.log\n*.tmp\n")]);
    let out = r.search(&r.client, &["-l", "printk"]);
    let why = "the ignore file .gitignore differs from the served commit and governs more than \
               10000 files";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), served);
}

/// The limit counts each file once, though two entries of the skip list
/// cover it: a new directory `!new/`, which sorts before the `/` of a
/// changed top `.gitignore`; and a commit that replaced the file `a` with
/// a directory of files, with an untracked `a-b/` between `a` and `a/...`
/// on the skip list. 6,000 files each: the merged answer.
#[test]
fn the_limit_counts_each_file_once() {
    let mut files = FILES.to_vec();
    files.push(("a", "printk a\n"));
    let r = Remote::new(&files);
    let many = |dir: &str| {
        let many: Vec<(String, String)> = (0..6_000)
            .map(|i| (format!("{dir}/{i:04}.c"), "printk\n".to_owned()))
            .collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        r.s.write(&r.client, &many);
    };
    r.s.write(&r.client, &[(".gitignore", "*.log\n*.tmp\n")]);
    many("!new");
    r.same("", &["-c", "printk"]);
    reset(&r);
    r.s.git(&r.client, &["rm", "-q", "a"]);
    many("a");
    r.s.commit(&r.client, "a directory");
    r.s.write(&r.client, &[("a-b/x.c", "printk x\n")]);
    r.same("", &["-c", "printk"]);
}

/// Tracked files that the client's own excludes ignore (its global excludes
/// file, its `info/exclude`, also from a linked worktree, a directory
/// pattern, a rule of one that the other negates) are left out, as its
/// local index leaves them out.
#[test]
fn tracked_files_the_clients_excludes_ignore_are_left_out() {
    let r = Remote::new(&FILES);
    let global = r.s.path("config");
    for (name, exclude) in [
        ("global", global.join("git/ignore")),
        ("info", r.client.join(".git/info/exclude")),
    ] {
        for pattern in ["*.h\n", "dir/sub/\n", "e.c\n"] {
            reset(&r);
            r.s.write(
                exclude.parent().unwrap(),
                &[(exclude.file_name().unwrap().to_str().unwrap(), pattern)],
            );
            r.s.write(&r.client, &[("a.c", "printk edited\n")]);
            for args in [&["printk"][..], &["-l", "printk"]] {
                r.same("", args);
            }
            std::fs::remove_file(&exclude).unwrap();
            let _ = name;
        }
    }
    // Where the two disagree, `info/exclude` decides, as in the walk.
    let info = r.client.join(".git/info/exclude");
    for (mine, global_rule) in [("e.c\n", "!e.c\n"), ("!e.c\n", "e.c\n")] {
        reset(&r);
        r.s.write(&r.client, &[(".git/info/exclude", mine)]);
        r.s.write(&global, &[("git/ignore", global_rule)]);
        r.s.write(&r.client, &[("a.c", "printk edited\n")]);
        for args in [&["printk"][..], &["-l", "printk"]] {
            r.same("", args);
        }
        std::fs::remove_file(&info).unwrap();
        std::fs::remove_file(global.join("git/ignore")).unwrap();
    }
    reset(&r);
    let tree = r.s.path("linked");
    r.s.git(
        &r.client,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &tree.display().to_string(),
            &r.commit,
        ],
    );
    r.s.write(&r.client, &[(".git/info/exclude", "*.h\n")]);
    let tree = std::fs::canonicalize(tree).unwrap();
    let out = r.search(&tree, &["-l", "printk"]);
    assert_eq!(r.warnings(&out), "");
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ne.c\n");
}

/// One change set that interleaves the client's files with the server's,
/// in every output mode.
#[test]
fn an_interleaved_change_set_answers_as_a_local_index_in_every_mode() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(
        c,
        &[
            ("a.c", "printk a changed\nother\nprintk again\n"),
            ("dir/n.c", "PRINTK n\nother n\n"),
            ("dir/sub/c.h", "printk c\n"),
            ("y.c", "x\nprintk y\nz\n"),
        ],
    );
    std::fs::remove_file(c.join("e.c")).unwrap();
    for (rel, args) in [
        ("", &["printk"][..]),
        ("", &["--heading", "printk"]),
        ("", &["--no-heading", "-n", "printk"]),
        ("", &["--heading", "-N", "printk"]),
        ("", &["-C2", "printk"]),
        ("", &["-o", "pr.ntk"]),
        ("", &["-i", "printk"]),
        ("", &["oth[a-z]r"]),
        ("", &["-U", "printk.*\\n.*other"]),
        ("", &["-l", "printk"]),
        ("", &["-c", "printk"]),
        ("", &["--count-matches", "printk"]),
        ("", &["--json", "--matches", "printk"]),
        ("", &["--json", "-e", "printk", "-e", "other"]),
        ("", &["--approx-counts", "printk"]),
        ("", &["--and", "-e", "printk", "-e", "other"]),
        ("", &["--or", "-e", "printk", "-e", "zzz"]),
        ("", &["--expr", "printk AND (other OR again)"]),
        ("", &["-e", "printk", "-e", "other"]),
        ("", &["-l", "printk", "a.c", "dir"]),
        ("dir", &["printk"]),
        ("dir", &["-l", "printk", "../y.c"]),
        ("", &["-l", "-g", "*.c", "printk"]),
        ("", &["-l", "--iglob", "DIR/**", "printk"]),
        ("", &["--color", "always", "--heading", "printk"]),
        ("", &["--stats", "-e", "printk", "-e", "other"]),
        ("", &["--stats", "--no-heading", "-o", "pr.ntk"]),
        ("", &["--stats", "-C1", "--color", "always", "printk"]),
        ("", &["--stats", "--expr", "printk AND other"]),
        ("", &["--stats", "-c", "printk"]),
        (
            "",
            &["--stats", "--count-matches", "-e", "printk", "-e", "other"],
        ),
        ("", &["--stats", "-l", "-g", "!a.c", "printk"]),
        ("", &["--stats", "-c", "-U", "printk.*\\n.*other"]),
        ("dir", &["--stats", "-l", "printk"]),
        ("", &["--stats", "-g", "*.c", "printk"]),
        ("", &["--stats", "-g", "!a.c", "printk"]),
        ("", &["--stats", "printk", "a.c", "dir"]),
        ("dir", &["--stats", "printk"]),
        ("", &["nothing-matches"]),
        ("", &["-g", "*.none", "printk"]),
        ("", &["("]),
    ] {
        // Only these are refused: a table of searches that fail alike on
        // both sides would test nothing.
        let refused = args == ["("] || args == ["-g", "*.none", "printk"];
        let code = r.same(rel, args);
        assert!(refused || code != Some(2), "{rel} {args:?} failed");
    }
}

/// Local changes that match nothing, so the client sends no matches and
/// streams the server's rendered output (adding its own files and bytes to
/// the statistics): in the modes that count files, as a local index prints.
#[test]
fn local_changes_that_match_nothing_stream_the_servers_output() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(
        c,
        &[("z.c", "zzz other changed\n"), ("y.c", "nothing here\n")],
    );
    for (rel, args) in [
        ("", &["--stats", "printk"][..]),
        ("", &["--stats", "-i", "printk"]),
        ("", &["--stats", "--no-heading", "-o", "pr.ntk"]),
        ("", &["--stats", "-l", "printk"]),
        ("", &["--stats", "-g", "*.c", "printk"]),
        ("dir", &["--stats", "printk"]),
        ("", &["--json", "printk"]),
        ("", &["--json", "--stats", "printk"]),
        ("", &["--json", "--matches", "printk"]),
        ("", &["--json", "--stats", "-e", "printk", "-e", "other"]),
        ("", &["--stats", "--json", "--matches", "nothing-matches"]),
        ("", &["--stats", "nothing-matches"]),
    ] {
        let code = r.same(rel, args);
        assert_ne!(code, Some(2), "{rel} {args:?} failed");
        // The server is asked for its output as it prints, not a frame a
        // file, except for the counts of `--json` alone.
        if rel.is_empty() {
            let counts = args.contains(&"--json") && !args.contains(&"--matches");
            let (_, q) = r.query_sent(args);
            assert_eq!(q["params"]["rendered"] == true, !counts, "{args:?}: {q}");
        }
    }
    // The totals are the files and bytes of both sides, as rg's: the five
    // visible text files of the served commit and y.c, z.c counted once.
    let out = stdout(&r.search(c, &["--stats", "printk"]));
    assert_eq!(
        stat(&out, "files searched"),
        Some("6 files searched".into()),
        "{out}"
    );
    let Ok(want) = std::process::Command::new("rg")
        .current_dir(c)
        // The index holds no binary file.
        .args(["--stats", "-g", "!bin.dat", "printk"])
        .output()
    else {
        eprintln!("skipped: rg is not on PATH");
        return;
    };
    for key in STAT_KEYS {
        assert_eq!(stat(&out, key), stat(&stdout(&want), key), "{key}: {out}");
    }
}

/// The line of `--stats` output that ends with ` key`.
fn stat(out: &str, key: &str) -> Option<String> {
    let end = format!(" {key}");
    out.lines().find(|l| l.ends_with(&end)).map(str::to_owned)
}

const STAT_KEYS: [&str; 5] = [
    "matches",
    "matched lines",
    "files contained matches",
    "files searched",
    "bytes searched",
];

/// A PATH that is only a changed file that matches nothing: exit 1, and
/// the statistics count that one file, as rg does.
#[test]
fn a_path_of_only_a_changed_file_that_matches_nothing_exits_one() {
    let r = Remote::new(&FILES);
    r.s.write(&r.client, &[("z.c", "zzz changed\n")]);
    for args in [
        &["--stats", "printk", "z.c"][..],
        &["--json", "--stats", "printk", "z.c"],
        &["--stats", "-c", "printk", "z.c"],
        &["--stats", "-l", "printk", "z.c"],
    ] {
        r.same("", args);
        let out = r.search(&r.client, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        assert_eq!(r.warnings(&out), "", "{args:?}");
    }
    let out = stdout(&r.search(&r.client, &["--stats", "printk", "z.c"]));
    assert_eq!(
        stat(&out, "files searched"),
        Some("1 files searched".into()),
        "{out}"
    );
    let rg = std::process::Command::new("rg")
        .current_dir(&r.client)
        .args(["--stats", "printk", "z.c"])
        .output();
    let Ok(want) = rg else {
        eprintln!("skipped: rg is not on PATH");
        return;
    };
    assert_eq!(want.status.code(), Some(1));
    for key in STAT_KEYS {
        assert_eq!(stat(&out, key), stat(&stdout(&want), key), "{key}: {out}");
    }
}

/// A file's matches past its first 1,000 matched lines print without
/// colour, whichever side searched the file: the server's big file and
/// the client's print as a local index prints them.
#[test]
fn the_colour_bound_holds_per_file_on_both_sides() {
    let big =
        |name: &str| -> String { (0..1_003).map(|i| format!("printk {name} {i}\n")).collect() };
    let (served, changed) = (big("served"), big("changed"));
    let r = Remote::new(&[
        ("a.c", "printk a\n"),
        ("s.c", &served),
        ("z.c", "printk z\n"),
    ]);
    r.s.write(
        &r.client,
        &[("a.c", "printk a changed\n"), ("m.c", &changed)],
    );
    for args in [
        &["--color", "always", "-n", "printk"][..],
        &["--color", "always", "--no-heading", "-C1", "printk"],
        &["--color", "always", "--stats", "printk"],
        &["--color", "always", "-o", "printk"],
    ] {
        r.same("", args);
    }
    let out = stdout(&r.search(&r.client, &["--color", "always", "printk"]));
    assert_eq!(
        out.matches("\x1b[1m\x1b[31m").count(),
        1 + 1_000 + 1_000 + 1
    );
}

/// More files differ than a query may list, staged and then untracked:
/// the server's answer alone, and the reason.
#[test]
fn past_the_limit_the_answer_is_the_servers_alone() {
    let r = Remote::new(&FILES);
    let many: Vec<(String, String)> = (0..10_001)
        .map(|i| (format!("many/{i:05}.c"), "printk\n".to_owned()))
        .collect();
    let many: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    r.s.write(&r.client, &many);
    r.s.git(&r.client, &["add", "many"]);
    let out = r.search(&r.client, &["-l", "printk"]);
    let why = format!(
        "10001 files differ from the served commit {}; the limit is 10000",
        &r.commit[..7]
    );
    assert_eq!(stderr(&out), crate::remote::ignored(&why));
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    let quiet = r.search(&r.client, &["--ignore-local-changes", "-l", "printk"]);
    assert_eq!(
        (stderr(&quiet), stdout(&quiet)),
        (String::new(), stdout(&out))
    );
    // Untracked, they are one path, `many/`: the walk of it stops at the
    // 10,001st file, before any is read.
    r.s.git(&r.client, &["reset", "-q"]);
    let out = r.search(&r.client, &["-l", "printk"]);
    let why = format!(
        "more than 10000 files differ from the served commit {}",
        &r.commit[..7]
    );
    assert_eq!(stderr(&out), crate::remote::ignored(&why));
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
}

/// A change, and the reason it gives for ignoring the checkout's changes;
/// an empty reason: none.
type Unsound = (Change, &'static str);

/// Each checkout whose changes git cannot list soundly: the server's
/// answer alone, with an edit of `a.c` that it ignores, and the reason.
#[test]
fn each_unsound_checkout_gets_the_servers_answer_and_the_reason() {
    let r = Remote::new(&FILES);
    let served = "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n";
    let cases: [Unsound; 12] = [
        (
            |r, c| {
                r.s.git(c, &["update-index", "--assume-unchanged", "z.c"]);
            },
            "git hides changes to 1 file (assume-unchanged or skip-worktree)",
        ),
        (
            |r, c| {
                r.s.git(c, &["update-index", "--skip-worktree", "z.c"]);
            },
            "git hides changes to 1 file (assume-unchanged or skip-worktree)",
        ),
        (
            |r, c| {
                r.s.git(c, &["config", "core.sparseCheckout", "true"]);
            },
            "the checkout is sparse (core.sparseCheckout)",
        ),
        (
            |r, c| {
                r.s.git(c, &["config", "core.autocrlf", "true"]);
            },
            "git converts files (core.autocrlf=true)",
        ),
        (
            |r, c| r.s.write(c, &[(".git/info/attributes", "*.c eol=crlf\n")]),
            "git converts files (the attribute eol=crlf applies to .hidden.c)",
        ),
        (
            // The legacy `crlf` is `text`: a clean clone holds CRLF here.
            |r, c| {
                r.s.git(c, &["config", "core.eol", "crlf"]);
                r.s.write(c, &[(".git/info/attributes", "*.c crlf\n")]);
            },
            "git converts files (the attribute crlf applies to .hidden.c)",
        ),
        (
            // `crlf=auto` is `text=auto`.
            |r, c| {
                r.s.git(c, &["config", "core.eol", "crlf"]);
                r.s.write(c, &[(".git/info/attributes", "*.c crlf=auto\n")]);
            },
            "git converts files (the attribute crlf=auto applies to .hidden.c)",
        ),
        (
            |r, _| {
                r.s.write(&r.s.path("config"), &[("git/attributes", "*.h eol=crlf\n")])
            },
            "git converts files (the attribute eol=crlf applies to dir/sub/c.h)",
        ),
        (
            |r, c| {
                let file = r.s.path("attributes");
                r.s.write(&file, &[("x", "*.h text working-tree-encoding=UTF-16\n")]);
                let path = file.join("x").display().to_string();
                r.s.git(c, &["config", "core.attributesFile", &path]);
            },
            "git converts files (the attribute working-tree-encoding=UTF-16 applies to dir/sub/c.h)",
        ),
        (
            |r, c| {
                r.s.git(c, &["config", "filter.up.smudge", "cat"]);
                r.s.write(c, &[(".git/info/attributes", "*.c filter=up\n")]);
            },
            "git converts files (the filter up applies to 5 files)",
        ),
        (
            |r, c| {
                let info = format!("160000,{},sub", r.commit);
                r.s.git(c, &["update-index", "--add", "--cacheinfo", &info]);
                std::fs::create_dir(c.join("sub")).unwrap();
            },
            "the checkout holds a submodule (sub)",
        ),
        (
            |r, _| r.s.write(r.s.tmp.path(), &[(".ignore", "*.h\n")]),
            "an ignore file above the checkout applies ({tmp}/.ignore)",
        ),
    ];
    let tmp = std::fs::canonicalize(r.s.tmp.path()).unwrap();
    for (change, why) in cases {
        reset(&r);
        let _ = std::fs::remove_file(r.s.tmp.path().join(".ignore"));
        for args in [
            &["config", "--unset", "core.sparseCheckout"][..],
            &["config", "--unset", "core.autocrlf"],
            &["config", "--unset", "core.eol"],
            &["config", "--unset", "core.attributesFile"],
            &["config", "--remove-section", "filter.up"],
            &[
                "update-index",
                "--no-skip-worktree",
                "--no-assume-unchanged",
                "z.c",
            ],
        ] {
            let _ = r.s.git_output(&r.client, args);
        }
        let _ = std::fs::remove_file(r.client.join(".git/info/attributes"));
        let _ = std::fs::remove_file(r.s.path("config/git/attributes"));
        let _ = std::fs::remove_file(r.client.join(".git/info/exclude"));
        r.s.write(&r.client, &[("a.c", "none\n")]);
        change(&r, &r.client);
        let out = r.search(&r.client, &["-l", "printk"]);
        let why = why
            .replace("{tmp}", &tmp.display().to_string())
            .replace("{client}", &r.client.display().to_string());
        assert_eq!(stderr(&out), crate::remote::ignored(&why));
        assert_eq!(stdout(&out), served, "{why}");
        // The same answer, asked for: no warning.
        let quiet = r.search(&r.client, &["--ignore-local-changes", "-l", "printk"]);
        assert_eq!(
            (stderr(&quiet), stdout(&quiet)),
            (String::new(), served.into()),
            "{why}"
        );
    }
    // A filter that applies to no file converts nothing.
    reset(&r);
    let _ = std::fs::remove_file(r.client.join(".git/info/exclude"));
    let _ = std::fs::remove_file(r.s.tmp.path().join(".ignore"));
    r.s.git(&r.client, &["config", "filter.up.smudge", "cat"]);
    r.same("", &["-l", "printk"]);
}

/// A checkout whose git settings are all empty (no setting in its config
/// file, nor in the global or system ones) converts nothing: the search
/// merges its local changes, as a local index does.
#[test]
fn a_checkout_with_no_settings_merges_its_local_changes() {
    let r = Remote::new(&FILES);
    r.s.write(&r.client, &[("a.c", "none\n")]);
    std::fs::write(r.client.join(".git/config"), "").unwrap();
    // No installation config file either, which a machine may have.
    let mut cmd = r.command(&r.addr, &r.client, &["-l", "printk"]);
    let out = r.tried(|| cmd.env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap());
    assert_eq!(r.warnings(&out), "");
    assert_eq!(stdout(&out), "dir/b.c\ndir/sub/c.h\ne.c\n");
}

/// A repository whose commit converts `*.bat` to CRLF on checkout: the blob
/// holds LF and every checkout CRLF, so git status is clean. The client
/// merges its changes as a local index of its checkout does, `\r` and `$`
/// included, and refuses when `.gitattributes`, global `-text`, or
/// `info/attributes` changes or suppresses the conversion.
#[test]
fn files_that_the_commit_converts_to_crlf_are_compared() {
    let files = [
        (".gitattributes", "*.bat eol=crlf\n"),
        ("b.c", "printk b\n"),
        ("run.bat", "echo printk one\nexit\n"),
    ];
    let checkout = |s: &Sandbox, origin: &Path| {
        std::fs::remove_file(origin.join("run.bat")).unwrap();
        s.git(origin, &["checkout", "--", "run.bat"]);
    };
    // A git before 2.40 cannot ask the commit's attributes: the index
    // records no commit, and nothing here is compared.
    let s = Sandbox::new();
    if !s.has_check_attr_source() {
        let origin = s.repo("origin", &files);
        checkout(&s, &origin);
        let (_, stderr) = s.index(&origin, "idx");
        assert!(
            stderr.contains("run.bat differs from its blob in HEAD"),
            "{stderr}"
        );
        return;
    }
    let r = Remote::built(&[], &files, checkout);
    assert_eq!(
        std::fs::read(r.client.join("run.bat")).unwrap(),
        b"echo printk one\r\nexit\r\n"
    );
    assert_eq!(r.s.git(&r.client, &["status", "--porcelain"]), "");
    let all = [
        &["printk"][..],
        &["-e", r"\r"],
        &["one$"],
        &["-c", r"one\r$"],
    ];
    for edit in [
        None,
        Some("echo printk two\r\nexit\r\n"),
        Some("echo printk three\nexit\n"),
    ] {
        if let Some(edit) = edit {
            r.s.write(&r.client, &[("run.bat", edit), ("b.c", "none\n")]);
        }
        for args in all {
            r.same("", args);
        }
    }
    reset(&r);
    // The commit's attributes differ here: the server's answer alone.
    r.s.write(
        &r.client,
        &[(".gitattributes", "*.bat eol=crlf\n*.c eol=lf\n")],
    );
    let out = r.search(&r.client, &["-l", "printk"]);
    assert_eq!(
        stderr(&out),
        crate::remote::ignored("git converts files (the attribute eol=crlf applies to run.bat)")
    );
    assert_eq!(stdout(&out), "b.c\nrun.bat\n");
    reset(&r);
    // A clone that holds LF where the commit has CRLF gets the server's answer.
    let lf = |path: &str, attr: &str| {
        std::fs::remove_file(r.client.join("run.bat")).unwrap();
        r.s.git(&r.client, &["checkout", "--", "run.bat"]);
        let out = r.search(&r.client, &["-c", r"\r"]);
        let why = format!("git converts files (the attribute {attr} applies to {path})");
        assert_eq!(stderr(&out), crate::remote::ignored(&why));
        assert_eq!(stdout(&out), "run.bat:2\n");
    };
    let none = "text or eol or crlf or ident or working-tree-encoding";
    r.s.write(&r.s.path("config"), &[("git/attributes", "*.bat -text\n")]);
    lf("run.bat", "eol=crlf");
    std::fs::remove_file(r.s.path("config/git/attributes")).unwrap();
    for line in ["*.bat eol=lf\n", "*.bat -eol\n"] {
        r.s.write(&r.client, &[(".git/info/attributes", line)]);
        lf(".gitattributes", none);
        assert_eq!(r.s.git(&r.client, &["status", "--porcelain"]), "");
    }
    std::fs::remove_file(r.client.join(".git/info/attributes")).unwrap();
    reset(&r);
    r.s.write(&r.client, &[(".gitattributes", "")]);
    lf("run.bat", "eol=crlf");
    r.s.commit(&r.client, "dropped");
    lf("run.bat", "eol=crlf");
}

/// A clone whose `.gitattributes` is deleted or edited after the checkout
/// still holds the bytes that the commit's conversions wrote, and git status
/// shows only the attributes file. Whichever conversion the commit made, the
/// client names it and answers as served; a deleted `.gitattributes` that
/// converted nothing is merged.
#[test]
fn an_attributes_file_that_differs_from_the_commit_keeps_its_conversions() {
    let up = [
        ("filter.up.smudge", "tr a-z A-Z"),
        ("filter.up.clean", "tr A-Z a-z"),
    ];
    let eol = [("core.eol", "crlf")];
    let cases: [Case; 5] = [
        ("*.txt ident\n", &[], "ident"),
        ("*.txt filter=up\n", &up, "filter=up"),
        ("*.txt text\n", &eol, "text"),
        ("*.txt crlf\n", &eol, "crlf"),
        ("*.txt eol=crlf\n", &[], "eol=crlf"),
    ];
    for (attributes, config, attr) in cases {
        let a = if attr == "ident" {
            "printk a $Id$\n"
        } else {
            "printk a\n"
        };
        for deleted in [true, false] {
            let files = [
                (".gitattributes", attributes),
                ("a.txt", a),
                ("b.txt", "other\n"),
            ];
            let r = match attr {
                // The served checkout holds what a clone holds: CRLF.
                "eol=crlf" => Remote::built(&[], &files, |s, origin| {
                    for name in ["a.txt", "b.txt"] {
                        std::fs::remove_file(origin.join(name)).unwrap();
                    }
                    s.git(origin, &["checkout", "--", "a.txt", "b.txt"]);
                }),
                _ => Remote::new(&files),
            };
            let c = &r.client;
            for (key, value) in config {
                r.s.git(c, &["config", key, value]);
            }
            std::fs::remove_file(c.join("a.txt")).unwrap();
            r.s.git(c, &["checkout", "--", "a.txt"]);
            // Past git's racy window, a.txt is stat-clean whatever the attributes say.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            r.s.git(c, &["update-index", "-q", "--refresh"]);
            match deleted {
                true => std::fs::remove_file(c.join(".gitattributes")).unwrap(),
                false => r.s.write(c, &[(".gitattributes", "# dropped\n")]),
            }
            r.s.write(c, &[("b.txt", "printk b\n")]);
            let status = r.s.git(c, &["status", "--porcelain"]);
            let want = if deleted { " D" } else { " M" };
            assert_eq!(
                status,
                format!("{want} .gitattributes\n M b.txt\n"),
                "{attr}"
            );
            let out = r.search(c, &["-l", "printk"]);
            let why = format!("git converts files (the attribute {attr} applies to a.txt)");
            assert_eq!(
                stderr(&out),
                crate::remote::ignored(&why),
                "{attr} {deleted}"
            );
            assert_eq!(stdout(&out), "a.txt\n", "{attr} {deleted}");
        }
    }
    // A `.gitattributes` that was staged, then deleted: git reads the index's.
    let r = Remote::new(&[("a.txt", "printk a $Id$\n"), ("b.txt", "other\n")]);
    let c = &r.client;
    r.s.write(c, &[(".gitattributes", "*.txt ident\n")]);
    r.s.git(c, &["add", ".gitattributes"]);
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    r.s.git(c, &["update-index", "-q", "--refresh"]);
    std::fs::remove_file(c.join(".gitattributes")).unwrap();
    assert_eq!(
        r.s.git(c, &["status", "--porcelain"]),
        "AD .gitattributes\n"
    );
    // The index holds the staged file; the clone's a.txt has `$Id: ...$`.
    let out = r.search(c, &["-l", "printk"]);
    let why = "git converts files (the attribute ident applies to a.txt)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), "a.txt\n");
    // One daemon at a time.
    drop(r);
    // A deleted `.gitattributes` that converted nothing: merged.
    let files = [
        (".gitattributes", "*.txt eol=lf\n"),
        ("a.txt", "printk a\n"),
    ];
    let r = Remote::new(&files);
    std::fs::remove_file(r.client.join(".gitattributes")).unwrap();
    r.s.write(&r.client, &[("b.txt", "printk b\n")]);
    r.same("", &["-l", "printk"]);
}

#[test]
fn a_deleted_attributes_file_keeps_its_global_macro_conversion() {
    let r = Remote::new(&[
        (".gitattributes", "*.txt keyword\n"),
        ("a.txt", "printk a $Id$\n"),
    ]);
    let c = &r.client;
    r.s.write(
        &r.s.path("config"),
        &[("git/attributes", "[attr]keyword ident\n")],
    );
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    assert!(
        std::fs::read_to_string(c.join("a.txt"))
            .unwrap()
            .contains("$Id:")
    );
    std::fs::remove_file(c.join(".gitattributes")).unwrap();
    assert_eq!(
        r.s.git(c, &["status", "--porcelain"]),
        " D .gitattributes\n"
    );
    assert_eq!(
        r.s.git(c, &["check-attr", "ident", "--", "a.txt"]),
        "a.txt: ident: set\n"
    );
    let out = r.search(c, &["-l", "Id:"]);
    assert_eq!(
        stderr(&out),
        crate::remote::ignored("git converts files (the attribute ident applies to a.txt)")
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn an_empty_attribute_value_keeps_the_rest_of_the_source_answer() {
    let r = Remote::new(&[
        (".gitattributes", "a.txt eol=\nb.txt ident\n"),
        ("a.txt", "printk a\n"),
        ("b.txt", "printk b $Id$\n"),
    ]);
    std::fs::remove_file(r.client.join(".gitattributes")).unwrap();
    let out = r.search(&r.client, &["-l", "Id:"]);
    assert_eq!(
        stderr(&out),
        crate::remote::ignored("git converts files (the attribute ident applies to b.txt)")
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn an_unrelated_info_pattern_does_not_hide_the_conversion_name() {
    let r = Remote::new(&[("a.txt", "printk café\n")]);
    let c = &r.client;
    r.s.write(
        c,
        &[
            (".git/info/attributes", "*.md -text\n"),
            (".gitattributes", "*.txt working-tree-encoding=ISO-8859-1\n"),
        ],
    );
    r.s.git(c, &["add", ".gitattributes"]);
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    assert_eq!(std::fs::read(c.join("a.txt")).unwrap(), b"printk caf\xe9\n");
    std::fs::remove_file(c.join(".gitattributes")).unwrap();
    assert_eq!(
        r.s.git(c, &["status", "--porcelain"]),
        "AD .gitattributes\n"
    );
    let out = r.search(c, &["-l", "printk"]);
    assert_eq!(stdout(&out), "a.txt\n");
    assert_eq!(
        stderr(&out),
        crate::remote::ignored(
            "git converts files (the attribute working-tree-encoding=ISO-8859-1 applies to a.txt)"
        )
    );
}

#[test]
fn staging_an_attribute_removal_keeps_the_clients_head_conversion() {
    let r = Remote::new(&[("a.txt", "printk a $Id$\n")]);
    let c = &r.client;
    r.s.write(c, &[(".gitattributes", "*.txt ident\n")]);
    r.s.commit(c, "ident");
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    assert!(
        std::fs::read_to_string(c.join("a.txt"))
            .unwrap()
            .contains("$Id:")
    );
    std::thread::sleep(std::time::Duration::from_millis(1100));
    r.s.git(c, &["update-index", "-q", "--refresh"]);
    r.s.write(c, &[(".gitattributes", "# dropped\n")]);
    r.s.git(c, &["add", ".gitattributes"]);
    assert_eq!(
        r.s.git(c, &["status", "--porcelain"]),
        "M  .gitattributes\n"
    );
    let out = r.search(c, &["-l", "Id:"]);
    assert_eq!(
        stderr(&out),
        crate::remote::ignored("git converts files (the attribute ident applies to a.txt)")
    );
    assert_eq!(out.status.code(), Some(1));
}

/// `text` converts nothing on checkout where the platform's line ending is
/// LF: a repository with `* text` and LF files is compared.
#[test]
fn a_text_attribute_that_changes_nothing_is_compared() {
    let r = Remote::new(&[
        (".gitattributes", "* text\n"),
        ("a.c", "printk a\n"),
        ("b.c", "b\n"),
    ]);
    r.s.write(&r.client, &[("a.c", "none\n"), ("b.c", "printk b\n")]);
    r.same("", &["printk"]);
    r.same("", &["-l", "printk"]);
}

#[test]
fn line_ending_attributes_follow_git_precedence() {
    // The last column: `attr.tree` reads `-text` as `text` unspecified, so
    // it refuses these where git writes the blob.
    let cases = [
        ("text eol=lf", None, true),
        ("text=auto eol=lf", None, true),
        ("crlf eol=lf", None, true),
        ("text=input crlf", None, true),
        ("crlf=input", None, true),
        ("text=other crlf", Some("crlf"), true),
        ("text=other crlf=auto", Some("crlf=auto"), true),
        ("-text crlf", None, false),
        ("-text eol=crlf", None, false),
        ("-crlf eol=crlf", None, false),
    ];
    for (attributes, converter, tree) in cases {
        let attributes = format!("a.txt {attributes}\n");
        let r = Remote::new(&[
            (".gitattributes", &attributes),
            ("a.txt", "printk a\n"),
            ("b.txt", "other\n"),
        ]);
        let c = &r.client;
        r.s.git(c, &["config", "core.eol", "crlf"]);
        std::fs::remove_file(c.join("a.txt")).unwrap();
        r.s.git(c, &["checkout", "--", "a.txt"]);
        let bytes = if converter.is_some() {
            &b"printk a\r\n"[..]
        } else {
            &b"printk a\n"[..]
        };
        assert_eq!(
            std::fs::read(c.join("a.txt")).unwrap(),
            bytes,
            "{attributes}"
        );
        assert_eq!(r.s.git(c, &["status", "--porcelain"]), "", "{attributes}");
        r.s.write(c, &[("b.txt", "printk b\n")]);
        let args = ["-l", "printk"];
        // The second run has a global attributes file, which makes the
        // comparison of the answers with and without it count `eol=crlf`.
        for (global, from_tree) in [(false, false), (true, false), (false, true)] {
            if from_tree && !tree {
                continue;
            }
            if global {
                let file = r.s.path("global-attributes");
                r.s.write(&file, &[("x", "*.png binary\n")]);
                let path = file.join("x").display().to_string();
                r.s.git(c, &["config", "core.attributesFile", &path]);
            }
            if from_tree {
                r.s.git(c, &["config", "--unset", "core.attributesFile"]);
                r.s.git(c, &["config", "attr.tree", "HEAD"]);
            }
            let out = r.search(c, &args);
            let (warnings, expected) = match converter {
                Some(attr) => (
                    crate::remote::ignored(&format!(
                        "git converts files (the attribute {attr} applies to a.txt)"
                    )),
                    "a.txt\n",
                ),
                None => (String::new(), "a.txt\nb.txt\n"),
            };
            let on = format!("{attributes} global={global} tree={from_tree}");
            assert_eq!(r.warnings(&out), warnings, "{on}");
            assert_eq!(stdout(&out), expected, "{on}");
            assert!(out.status.success());
        }
    }
}

/// A checkout inside another directory or repository: rg and git stop at
/// the top of the repository, so a `.gitignore` above it, in a repository
/// or not, and the `info/exclude` of the repository around it are no rule
/// for it, while `.ignore` and `.rgignore` are, all the way up. The edit
/// of `a.c` is found; but under a pattern of the second kind the client
/// says so and gives the server's answer.
#[test]
fn a_checkout_nested_in_a_repository_ignores_only_its_ignore_files() {
    let r = Remote::new(&FILES);
    let tmp = std::fs::canonicalize(r.s.tmp.path()).unwrap();
    let served = "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n";
    let found = "dir/b.c\ndir/sub/c.h\ne.c\nz.c\n";
    r.s.write(&r.client, &[("a.c", "none\n"), ("z.c", "printk z\n")]);
    for what in ["a plain directory", "a repository"] {
        r.s.write(&tmp, &[(".gitignore", "*.c\n*.h\n")]);
        r.same("", &["-l", "printk"]);
        let out = r.search(&r.client, &["-l", "printk"]);
        assert_eq!(r.warnings(&out), "", "{what}");
        assert_eq!(stdout(&out), found, "{what}");
        r.s.git(&tmp, &["init", "-q"]);
        r.s.write(&tmp, &[(".git/info/exclude", "*.c\n")]);
    }
    for name in [".ignore", ".rgignore"] {
        r.s.write(&tmp, &[(name, "*.h\n")]);
        let out = r.search(&r.client, &["-l", "printk"]);
        let why = format!(
            "an ignore file above the checkout applies ({}/{name})",
            tmp.display()
        );
        assert_eq!(stderr(&out), crate::remote::ignored(&why));
        assert_eq!(stdout(&out), served, "{name}");
        std::fs::remove_file(tmp.join(name)).unwrap();
    }
}

/// A pattern of an `.ignore` above the checkout that names one path
/// outside it (anchored, no glob character), the checkout itself among
/// them, matches nothing in it, as rg tests neither the root of a walk nor
/// what lies above it: the edit of `a.c` is found, with no warning. A
/// pattern that can match below the root (a name anywhere, a glob, an
/// alternation, a path inside) is a rule, and the client says so.
#[test]
fn a_pattern_naming_a_path_outside_the_checkout_is_no_rule() {
    let r = Remote::new(&FILES);
    let tmp = std::fs::canonicalize(r.s.tmp.path()).unwrap();
    let name = r.client.strip_prefix(&tmp).unwrap().display().to_string();
    let served = "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n";
    let found = "dir/b.c\ndir/sub/c.h\ne.c\nz.c\n";
    r.s.write(&r.client, &[("a.c", "none\n"), ("z.c", "printk z\n")]);
    let why = format!(
        "an ignore file above the checkout applies ({}/.ignore)",
        tmp.display()
    );
    for pattern in [
        format!("/{name}/"),
        format!("!/{name}/"),
        format!("/{name}"),
        "/other/dir".to_owned(),
        "/origin/a.c".to_owned(),
    ] {
        r.s.write(&tmp, &[(".ignore", &format!("# a comment\n{pattern}\n"))]);
        let out = r.search(&r.client, &["-l", "printk"]);
        assert_eq!(r.warnings(&out), "", "{pattern}");
        assert_eq!(stdout(&out), found, "{pattern}");
    }
    for pattern in [
        format!("/{name}/dir/"),
        format!("!/{name}/a.c"),
        format!("{name}/*.h"),
        format!("/{name}/../other"),
        name.clone(),
        "/**/dir".to_owned(),
        "dir/".to_owned(),
        format!("/{{{name}}}/a.c"),
        format!("{{{name},zz}}/dir/"),
        format!("/{name}/{{dir}}/e.c"),
    ] {
        r.s.write(&tmp, &[(".ignore", &format!("{pattern}\n"))]);
        let out = r.search(&r.client, &["-l", "printk"]);
        assert_eq!(stderr(&out), crate::remote::ignored(&why), "{pattern}");
        assert_eq!(stdout(&out), served, "{pattern}");
    }
}

/// A filter with a clean command alone: git status compares the cleaned
/// file with its blob, so an edit that the filter drops is not listed.
/// The client ignores local changes and says why.
#[test]
fn a_clean_only_filter_ignores_local_changes() {
    let files = [
        (".gitattributes", "*.txt filter=strip\n"),
        ("a.c", "printk a\n"),
        ("notes.txt", "printk notes\n"),
    ];
    let r = Remote::new(&files);
    let c = &r.client;
    r.s.git(c, &["config", "filter.strip.clean", "grep -v SECRET"]);
    r.s.write(c, &[("notes.txt", "printk notes\nSECRET printk\n")]);
    r.s.git(c, &["add", "notes.txt"]);
    let out = r.search(c, &["printk"]);
    let why = "git converts files (the filter strip applies to 1 file)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), "a.c:printk a\nnotes.txt:printk notes\n");
}

/// An unchanged `.gitattributes` with `ident`: a clean clone holds
/// `$Id: <blob id> $` where the served file holds `$Id$`, and git status
/// shows no change. The client ignores local changes and says why.
#[test]
fn an_attribute_of_the_tree_that_converts_ignores_local_changes() {
    let files = [
        (".gitattributes", "*.c text ident\n"),
        ("a.c", "printk a $Id$\n"),
        ("e.c", "printk e\n"),
    ];
    let r = Remote::new(&files);
    r.s.git(&r.client, &["config", "core.autocrlf", "input"]);
    assert!(stdout(&r.oracle("", &["-l", "Id:"])).contains("a.c"));
    let out = r.search(&r.client, &["-l", "Id:"]);
    let why = "git converts files (the attribute ident applies to a.c)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), "");
}

#[test]
fn eol_config_values_are_case_insensitive() {
    let r = Remote::new(&[
        (".gitattributes", "*.txt text\n"),
        ("a.txt", "printk a\n"),
        ("b.txt", "other\n"),
    ]);
    let c = &r.client;
    r.s.git(c, &["config", "core.eol", "CRLF"]);
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    assert_eq!(std::fs::read(c.join("a.txt")).unwrap(), b"printk a\r\n");
    assert_eq!(r.s.git(c, &["status", "--porcelain"]), "");
    r.s.write(c, &[("b.txt", "printk b\n")]);
    let args = ["-l", "printk"];
    let out = r.search(c, &args);
    let why = "git converts files (the attribute text applies to a.txt)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), "a.txt\n");

    r.s.git(c, &["config", "core.autocrlf", "InPuT"]);
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    assert_eq!(std::fs::read(c.join("a.txt")).unwrap(), b"printk a\n");
    r.same("", &args);
}

/// A setting or an attribute that converts no tracked file: a value that a
/// later one overrides, `core.eol` with no `text` attribute, attributes
/// that convert nothing or that apply to no tracked file. The client
/// merges its changes.
#[test]
fn what_converts_no_tracked_file_merges_local_changes() {
    let r = Remote::new(&FILES);
    let cases: [Change; 8] = [
        |r, c| {
            r.s.git(c, &["config", "core.autocrlf", "input"]);
        },
        |r, c| {
            // Git ignores `core.eol` under `input`: the clone holds LF.
            r.s.git(c, &["config", "core.autocrlf", "input"]);
            r.s.git(c, &["config", "core.eol", "crlf"]);
            r.s.write(c, &[(".gitattributes", "*.c text\n")]);
        },
        |r, c| {
            r.s.git(c, &["config", "--global", "core.autocrlf", "true"]);
            r.s.git(c, &["config", "core.autocrlf", "false"]);
        },
        |r, c| {
            r.s.git(c, &["config", "--global", "core.sparseCheckout", "true"]);
            r.s.git(c, &["config", "core.sparseCheckout", "false"]);
        },
        |r, c| {
            r.s.git(c, &["config", "core.eol", "crlf"]);
        },
        |r, c| r.s.write(c, &[(".git/info/attributes", "*.c diff=cpp\n")]),
        |r, c| {
            let file = r.s.path("attributes");
            r.s.write(&file, &[("x", "*.dat binary\n*.c -text\n")]);
            let path = file.join("x").display().to_string();
            r.s.git(c, &["config", "core.attributesFile", &path]);
        },
        |r, _| {
            r.s.write(
                &r.s.path("config"),
                &[("git/attributes", "*.md text eol=crlf\n")],
            )
        },
    ];
    for change in cases {
        reset(&r);
        for args in [
            &["config", "--global", "--remove-section", "core"][..],
            &["config", "--unset", "core.autocrlf"],
            &["config", "--unset", "core.sparseCheckout"],
            &["config", "--unset", "core.eol"],
            &["config", "--unset", "core.attributesFile"],
        ] {
            let _ = r.s.git_output(&r.client, args);
        }
        let _ = std::fs::remove_file(r.client.join(".git/info/attributes"));
        let _ = std::fs::remove_file(r.s.path("config/git/attributes"));
        r.s.write(&r.client, &[("a.c", "none\n"), ("n.c", "printk n\n")]);
        change(&r, &r.client);
        r.same("", &["-l", "printk"]);
    }
}

/// A `PATH` whose `git` refuses the subcommands or options `refused` (a
/// `case` pattern): the git before 2.40, which has no `check-attr --source`.
fn git_refusing(r: &Remote, refused: &str) -> String {
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let bin = r.s.path("old-git");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in {refused}) echo 'unknown option' >&2; exit 129;; esac\ndone\nexec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    let mut mode = std::fs::metadata(bin.join("git")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(bin.join("git"), mode).unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    path.unwrap().into_string().unwrap()
}

/// A git before 2.40 has no `check-attr --source`: the client reads the
/// served commit's attributes through a temporary index, as 0.2.0 merged
/// the changes where an attributes file only gains a rule that converts
/// nothing. The real index is left as it was.
#[test]
fn a_git_without_check_attr_source_merges_local_changes() {
    let r = Remote::new(&FILES);
    let old = git_refusing(&r, "--source");
    r.s.write(
        &r.client,
        &[(".gitattributes", "*.jpg binary\n"), ("dir/b.c", "none\n")],
    );
    let index = r.s.git(&r.client, &["ls-files", "-s"]);
    let out = r.tried(|| {
        let mut cmd = r.command(&r.addr, &r.client, &["-l", "printk"]);
        cmd.env("PATH", &old).output().unwrap()
    });
    assert_eq!(r.warnings(&out), "");
    let want = r.oracle("", &["-l", "printk"]);
    assert_eq!(stdout(&out), stdout(&want));
    assert_eq!(stdout(&out), "a.c\ndir/sub/c.h\ne.c\n");
    assert_eq!(r.s.git(&r.client, &["ls-files", "-s"]), index);
}

/// The temporary index that a git before 2.40 reads the commit through must
/// not take the lock of the real one: with `.git/index.lock` held (a `git
/// add` at the time), the client still merges, and its own run leaves the
/// lock as it was.
#[cfg(unix)]
#[test]
fn reading_the_commit_through_a_temporary_index_leaves_the_index_lock_alone() {
    let r = Remote::new(&FILES);
    let old = git_refusing(&r, "--source");
    r.s.write(
        &r.client,
        &[(".gitattributes", "*.jpg binary\n"), ("dir/b.c", "none\n")],
    );
    let lock = r.client.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    let out = r.tried(|| {
        let mut cmd = r.command(&r.addr, &r.client, &["-l", "printk"]);
        cmd.env("PATH", &old).output().unwrap()
    });
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\ndir/sub/c.h\ne.c\n");
    assert!(lock.exists());
}

/// A git that has neither `check-attr --source` nor a temporary index to
/// read the tree through cannot compare an attributes file that differs
/// from the commit's, and the warning says why.
#[test]
fn a_git_that_cannot_read_the_commits_attributes_gives_that_reason() {
    let r = Remote::new(&FILES);
    let old = git_refusing(&r, "--source|read-tree");
    r.s.write(
        &r.client,
        &[(".gitattributes", "*.png binary\n"), ("a.c", "none\n")],
    );
    let out = r.tried(|| {
        let mut cmd = r.command(&r.addr, &r.client, &["-l", "printk"]);
        cmd.env("PATH", &old).output().unwrap()
    });
    let why = format!(
        "`git check-attr --source` (git 2.40) failed on {} (git failed: unknown option)",
        &r.commit[..7]
    );
    assert_eq!(stderr(&out), crate::remote::ignored(&why));
}

/// `info/attributes` can hide the conversion that the commit made
/// (`-ident` over its `ident`), and no `.gitattributes` is left to say so:
/// the client refuses, as only that file can tell.
#[test]
fn an_info_attribute_over_a_deleted_attributes_file_is_refused() {
    let files = [
        (".gitattributes", "*.txt ident\n"),
        ("a.txt", "printk a\n"),
        ("b.c", "printk b\n"),
    ];
    let r = Remote::new(&files);
    r.s.write(&r.client, &[(".git/info/attributes", "*.txt -ident\n")]);
    std::fs::remove_file(r.client.join(".gitattributes")).unwrap();
    r.s.write(&r.client, &[("b.c", "printk b again\n")]);
    let out = r.search(&r.client, &["-l", "printk"]);
    let why = "git converts files (the attribute text or eol or crlf or ident or \
               working-tree-encoding applies to .gitattributes)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
}

/// Under `attr.tree`, a `git` that cannot run `check-attr` gives the
/// server's answer and the reason that git converts files, not an error
/// that stops the search.
#[cfg(unix)]
#[test]
fn a_check_attr_that_fails_under_attr_tree_gives_the_servers_answer() {
    let r = Remote::new(&FILES);
    r.s.git(&r.client, &["config", "attr.tree", "HEAD"]);
    let old = git_refusing(&r, "check-attr");
    r.s.write(&r.client, &[("a.c", "none\n")]);
    let out = r.tried(|| {
        let mut cmd = r.command(&r.addr, &r.client, &["-l", "printk"]);
        cmd.env("PATH", &old).output().unwrap()
    });
    let why = "git converts files (the attribute text or eol or crlf or ident or \
               working-tree-encoding applies to .gitattributes)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
}

/// A KNOWN LIMIT. Where git normalizes line endings when it compares
/// (`eol=lf`, `text`, `text=auto`, `core.autocrlf=input`), a file saved
/// with CRLF and then staged is clean for git status, so the client does
/// not search it: a pattern that matches the carriage return misses it,
/// without a warning, where a local index finds it. The other changes are
/// merged. The test pins today's answer; when the limit is closed it fails.
#[test]
fn a_crlf_file_staged_where_git_normalizes_is_missed_known_limit() {
    let settings = [
        ("*.txt eol=lf\n", None),
        ("*.txt text\n", None),
        ("* text=auto\n", None),
        ("# no attribute\n", Some("input")),
    ];
    for (attributes, autocrlf) in settings {
        let r = Remote::new(&[
            (".gitattributes", attributes),
            ("a.txt", "needle\n"),
            ("b.txt", "other\n"),
        ]);
        let c = &r.client;
        if let Some(value) = autocrlf {
            r.s.git(c, &["config", "core.autocrlf", value]);
        }
        // Everything before the first search: a later change is watchman's.
        r.s.write(c, &[("a.txt", "needle\r\n"), ("b.txt", "needle too\n")]);
        r.s.git(c, &["add", "a.txt", "b.txt"]);
        let why = format!("{attributes:?} {autocrlf:?}");
        assert_eq!(
            r.s.git(c, &["status", "--porcelain"]),
            "M  b.txt\n",
            "{why}"
        );
        let args = ["-c", r"needle\r"];
        let local = r.oracle("", &args);
        assert_eq!(stdout(&local), "a.txt:1\n", "{why}");
        let out = r.search(c, &args);
        assert_eq!(
            (stdout(&out), out.status.code()),
            (String::new(), Some(1)),
            "{why}"
        );
        assert_eq!(r.warnings(&out), "", "{why}");
        // `$` matches the served LF copy, not the local CRLF file.
        let anchored = ["-c", "needle$"];
        assert_eq!(r.oracle("", &anchored).status.code(), Some(1), "{why}");
        assert_eq!(stdout(&r.search(c, &anchored)), "a.txt:1\n", "{why}");
        // The change that git lists is merged.
        r.same("", &["-c", "needle"]);
    }
}

/// `FMGREP_VERBOSE=1` adds one note: where the skip list came from, its
/// size, the files searched here, the served commit and the record. A
/// search that a server answers prints no spans, also when it merges. A
/// PATH or the cwd keeps fewer files: the note counts those.
#[test]
fn fmgrep_verbose_notes_where_local_changes_come_from() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(c, &[("a.c", "printk edited\n"), ("n.c", "printk n\n")]);
    let search_in = |cwd: &Path, args: &[&str], want: &str| {
        let out = r.tried(|| {
            let mut cmd = r.s.fmgrep(cwd);
            if let Some(daemon) = &r.daemon {
                cmd.env("WATCHMAN_SOCK", &daemon.sock);
            }
            (cmd.env("FMGREP_SERVER", &r.addr))
                .env("FMGREP_VERBOSE", "1")
                .args(args)
                .output()
                .unwrap()
        });
        assert_eq!(stdout(&out), want);
        let text = stderr(&out);
        let notes: Vec<String> = (text.lines())
            .filter(|l| l.starts_with("note: local changes from "))
            .map(str::to_owned)
            .collect();
        assert_eq!(notes.len(), 1, "{text}");
        assert!(!text.contains("note: span"), "{text}");
        notes[0].clone()
    };
    let search = || {
        search_in(
            c,
            &["-l", "printk"],
            "a.c\ndir/b.c\ndir/sub/c.h\ne.c\nn.c\n",
        )
    };
    let shape = format!(
        ": 2 paths on the skip list, 2 files (23 bytes) searched here; served commit {}; record ",
        &r.commit[..7]
    );
    let sources = match r.daemon {
        Some(_) => ["git, a new baseline", "watchman since the baseline"],
        None => ["git, as watchman cannot say"; 2],
    };
    for source in sources {
        let note = search();
        let want = format!("note: local changes from {source}{shape}");
        assert!(note.starts_with(&want), "{note}");
        let record = &note[want.len()..];
        match r.daemon {
            Some(_) => assert!(Path::new(record).is_file(), "{note}"),
            None => assert_eq!(record, "none"),
        }
    }
    r.s.write(c, &[("dir/b.c", "printk b edited\n")]);
    let scoped = [
        (
            c.clone(),
            &["-l", "printk", "dir"][..],
            "dir/b.c\ndir/sub/c.h\n",
        ),
        (c.join("dir"), &["-l", "printk"][..], "b.c\nsub/c.h\n"),
    ];
    for (cwd, args, want) in scoped {
        let note = search_in(&cwd, args, want);
        let counts = " on the skip list, 1 file (16 bytes) searched here; ";
        assert!(note.contains(counts), "{note}");
    }
}

/// `-l printk` through the server from the client's top, with git's
/// messages translated if it can: they must not hide what the client looks for.
fn search_in_french(r: &Remote) -> std::process::Output {
    r.tried(|| {
        r.command(&r.addr, &r.client, &["-l", "printk"])
            .env("LC_ALL", "fr_FR.UTF-8")
            .env("LANGUAGE", "fr")
            .output()
            .expect("spawn fmgrep")
    })
}

/// `path` with mode `mode`.
#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A local change that cannot be read, or a directory of the checkout that
/// cannot be listed, is left out of the answer and named on stderr, as rg
/// names what it cannot open. The server leaves out what the checkout
/// changed, so the file is in neither part.
#[cfg(unix)]
#[test]
fn a_local_change_that_cannot_be_read_is_named() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(
        c,
        &[
            ("a.c", "printk a edited\n"),
            ("nd/x.c", "printk x\n"),
            ("ut/a.c", "printk u\n"),
            ("ut/sub/s.c", "printk s\n"),
        ],
    );
    // Git lists `ut/` and may also say it cannot open `ut/sub`, as it reads
    // `ut` only until a first file; the client lists `ut` and names
    // `ut/sub` once; git says it cannot open `nd/`.
    chmod(&c.join("a.c"), 0o000);
    chmod(&c.join("nd"), 0o000);
    chmod(&c.join("ut/sub"), 0o000);
    let readable = std::fs::read(c.join("a.c")).is_ok();
    let out = search_in_french(&r);
    chmod(&c.join("a.c"), 0o644);
    chmod(&c.join("nd"), 0o755);
    chmod(&c.join("ut/sub"), 0o755);
    if readable {
        println!("skipped: the file can be read (running as root)");
        return;
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "dir/b.c\ndir/sub/c.h\ne.c\nut/a.c\n");
    let warnings = format!(
        "warning: git status: could not open directory 'nd/': Permission denied; untracked \
         files under it are not searched\n\
         warning: cannot list {ut}/sub: Permission denied (os error 13); files under it may be \
         missing from the answer\n\
         warning: skipping {a}: cannot read (Permission denied (os error 13))\n",
        ut = c.join("ut").display(),
        a = c.join("a.c").display()
    );
    assert_eq!(r.warnings(&out), warnings);
}

/// Git leaves out the tracked files of a directory it cannot open, as it
/// does the untracked ones, and says only that it could not open it: the
/// server's copy of those files answers, and the warning does not claim
/// that they are not searched.
#[cfg(unix)]
#[test]
fn a_tracked_directory_that_cannot_be_opened_is_answered_by_the_server() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(c, &[("e.c", "printk e edited\n")]);
    chmod(&c.join("dir"), 0o000);
    let readable = std::fs::read(c.join("dir/b.c")).is_ok();
    let out = search_in_french(&r);
    chmod(&c.join("dir"), 0o755);
    if readable {
        println!("skipped: the directory can be read (running as root)");
        return;
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    assert_eq!(
        r.warnings(&out),
        "warning: git status: could not open directory 'dir/': Permission denied; untracked \
         files under it are not searched\n"
    );
}

/// Git writes the name of a directory it cannot open as it is, a newline
/// included, and so its warning takes two lines: the search still names the
/// directory.
#[cfg(unix)]
#[test]
fn a_directory_whose_name_holds_a_newline_is_named() {
    let r = Remote::new(&FILES);
    let c = &r.client;
    r.s.write(c, &[("two\nlines/x.c", "printk two\n")]);
    chmod(&c.join("two\nlines"), 0o000);
    let readable = std::fs::read_dir(c.join("two\nlines")).is_ok();
    let out = search_in_french(&r);
    chmod(&c.join("two\nlines"), 0o755);
    if readable {
        println!("skipped: the directory can be read (running as root)");
        return;
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    assert_eq!(
        r.warnings(&out),
        "warning: git status: could not open directory 'two\nlines/': Permission denied; \
         untracked files under it are not searched\n"
    );
}

/// Through a server of one repository, from a clone with a local change: a
/// PATH that is a link into the tree is searched as its target and the
/// change is merged.
#[cfg(unix)]
#[test]
fn a_link_in_a_served_repository_is_searched_as_its_target() {
    let s = Sandbox::new();
    let one = s.repo(
        "one",
        &[
            ("make/core/a.mk", "printk core\n"),
            ("make/env.sh", "printk env\n"),
        ],
    );
    std::os::unix::fs::symlink("make/core", one.join("core")).unwrap();
    std::os::unix::fs::symlink("make/env.sh", one.join("env.sh")).unwrap();
    s.commit(&one, "links");
    let (index, _) = s.index(&one, "idx");
    let (_server, addr) = s.serve(&index, &["--no-watch"]);
    let clone = s.path("clone");
    s.git(
        s.tmp.path(),
        &[
            "clone",
            "-q",
            one.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    s.write(&clone, &[("make/core/a.mk", "printk edited\n")]);
    let ask = |args: &[&str]| {
        let mut cmd = s.fmgrep(&clone);
        cmd.env("FMGREP_SERVER", &addr).args(args);
        cmd.output().unwrap()
    };
    let out = ask(&["-l", "edited", "core"]);
    assert_eq!(stdout(&out), "core/a.mk\n", "{}", stderr(&out));
    let out = ask(&["-n", "env", "env.sh"]);
    assert_eq!(stdout(&out), "1:printk env\n", "{}", stderr(&out));
    // From outside every checkout, through a link into the edited clone: the
    // clone is the link's checkout, so its change is merged, with no warning.
    let outside = s.path("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(clone.join("make/core/a.mk"), outside.join("lnk")).unwrap();
    let mut cmd = s.fmgrep(&outside);
    cmd.env("FMGREP_SERVER", &addr)
        .args(["-l", "edited", "lnk"]);
    let out = cmd.output().unwrap();
    assert_eq!(stdout(&out), "lnk\n", "{}", stderr(&out));
    assert_eq!(stderr(&out), "");
    assert_eq!(out.status.code(), Some(0));
}

/// A macro of the global attributes file, used from `info/attributes`, can
/// undo the commit's `eol=crlf`: a file checked out again holds LF, git
/// status is clean, and neither the commit's, the index's nor HEAD's
/// attributes tell. While a `.gitattributes` differs, the client answers as
/// served and says so.
#[test]
fn a_global_macro_used_in_info_attributes_falls_back_while_attributes_differ() {
    let files = [
        (".gitattributes", "*.txt eol=crlf\n"),
        ("a.txt", "printk a\n"),
        ("b.txt", "other\n"),
    ];
    let r = Remote::built(&[], &files, |s, origin| {
        for name in ["a.txt", "b.txt"] {
            std::fs::remove_file(origin.join(name)).unwrap();
            s.git(origin, &["checkout", "--", name]);
        }
    });
    if !r.s.has_check_attr_source() {
        return;
    }
    r.s.write(
        &r.s.path("config"),
        &[("git/attributes", "[attr]lfonly eol=lf\n")],
    );
    r.s.write(&r.client, &[(".git/info/attributes", "*.txt lfonly\n")]);
    std::fs::remove_file(r.client.join("a.txt")).unwrap();
    r.s.git(&r.client, &["checkout", "--", "a.txt"]);
    assert_eq!(
        std::fs::read(r.client.join("a.txt")).unwrap(),
        b"printk a\n"
    );
    r.s.write(
        &r.client,
        &[(".gitattributes", "*.txt eol=crlf\n*.png binary\n")],
    );
    let out = r.search(&r.client, &["-l", r"printk a\r"]);
    let why = "git converts files (the attribute text or eol or crlf or ident or \
               working-tree-encoding applies to .gitattributes)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(stdout(&out), "a.txt\n");
}

/// A blank before `[attr]` in the commit's `.gitattributes` still defines the
/// macro, as for git: used from `info/attributes` it can stand for
/// `eol=crlf`, and the client answers as served.
#[test]
fn a_macro_defined_after_a_blank_and_used_in_info_attributes_falls_back() {
    let files = [
        (".gitattributes", " [attr]win text eol=crlf\n"),
        ("a.c", "printk a\n"),
        ("b.c", "other\n"),
    ];
    let r = Remote::built(&[], &files, |s, origin| {
        std::fs::remove_file(origin.join("a.c")).unwrap();
        s.git(origin, &["checkout", "--", "a.c"]);
    });
    if !r.s.has_check_attr_source() {
        return;
    }
    r.s.write(&r.client, &[(".git/info/attributes", "*.c win\n")]);
    std::fs::remove_file(r.client.join("a.c")).unwrap();
    r.s.git(&r.client, &["checkout", "--", "a.c"]);
    assert_eq!(
        std::fs::read(r.client.join("a.c")).unwrap(),
        b"printk a\r\n"
    );
    r.s.write(&r.client, &[("b.c", "printk b\n")]);
    let out = r.search(&r.client, &["-l", r"printk a\r"]);
    assert!(
        stderr(&out).contains("local changes are ignored"),
        "{}",
        stderr(&out)
    );
}

/// A rule in `info/attributes` that converts nothing, beside a tracked
/// `.gitattributes` that no one edited, is no reason to fall back: the
/// local edit merges.
#[test]
fn an_info_rule_that_converts_nothing_beside_an_unedited_attributes_file_merges() {
    let files = [
        (".gitattributes", "*.png binary\n"),
        ("a.txt", "printk a\n"),
        ("b.txt", "other\n"),
    ];
    let r = Remote::new(&files);
    r.s.write(&r.client, &[(".git/info/attributes", "*.c diff=cpp\n")]);
    r.s.write(&r.client, &[("b.txt", "printk b\n")]);
    let out = r.search(&r.client, &["-l", "printk"]);
    assert_eq!(r.warnings(&out), "");
    assert_eq!(stdout(&out), "a.txt\nb.txt\n");
}

/// A clone whose `.gitattributes` differs from the served commit's in a way
/// that converts nothing, and a new file. `config` sets up the command.
fn attributes_differ_without_a_conversion(
    run: impl Fn(&Remote) -> std::process::Output,
) -> (Remote, std::process::Output) {
    let files = [
        (".gitattributes", "*.c diff=cpp\n"),
        ("a.c", "printk a\n"),
        ("b.c", "other\n"),
    ];
    let r = Remote::new(&files);
    r.s.write(
        &r.client,
        &[
            (".gitattributes", "*.c diff=cpp\n*.h diff=cpp\n"),
            ("z.c", "printk z\n"),
        ],
    );
    let out = run(&r);
    (r, out)
}

/// `ls-tree` runs under git's own pathspec variables: `GIT_ICASE_PATHSPECS`
/// or `GIT_GLOB_PATHSPECS` in the environment made it fail, and the search
/// fell back to the served answer for no reason.
#[test]
fn a_pathspec_variable_in_the_environment_does_not_make_the_client_fall_back() {
    for var in ["GIT_ICASE_PATHSPECS", "GIT_GLOB_PATHSPECS"] {
        let (_, out) = attributes_differ_without_a_conversion(|r| {
            r.tried(|| {
                (r.command(&r.addr, &r.client, &["-l", "printk"]))
                    .env(var, "1")
                    .output()
                    .expect("spawn fmgrep")
            })
        });
        assert!(!stderr(&out).contains("ignored"), "{var}: {}", stderr(&out));
        assert_eq!(stdout(&out), "a.c\nz.c\n", "{var}");
    }
}

/// A `git` in a directory of the sandbox that runs `check` (a shell test on
/// its arguments) before the real one: it fails with `message`.
fn git_that_refuses(r: &Remote, check: &str, message: &str) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let bin = r.s.path("refusing-git");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\n{check} && {{ echo '{message}' >&2; exit 129; }}\nexec {} \"$@\"\n",
        real.display()
    );
    std::fs::write(bin.join("git"), script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap()
}

/// `ls-tree --format` is git 2.36: before it the check failed and the client
/// fell back. `-l` is older.
#[cfg(unix)]
#[test]
fn a_git_without_ls_tree_format_does_not_make_the_client_fall_back() {
    let (_, out) = attributes_differ_without_a_conversion(|r| {
        let path = git_that_refuses(
            r,
            "case \"$*\" in *--format*) true;; *) false;; esac",
            "error: unknown option format",
        );
        r.tried(|| {
            (r.command(&r.addr, &r.client, &["-l", "printk"]))
                .env("PATH", &path)
                .output()
                .expect("spawn fmgrep")
        })
    });
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\nz.c\n");
}

/// Thousands of differing `.gitattributes` files make a long argument list
/// for `ls-tree`; past the system's limit it fails with E2BIG. The paths go
/// in chunks, so that no run gets more than a thousand.
#[cfg(unix)]
#[test]
fn many_differing_attributes_files_do_not_make_the_client_fall_back() {
    const DIRS: usize = 2500;
    let mut names = Vec::new();
    for i in 0..DIRS {
        names.push(format!("d{i:04}/.gitattributes"));
    }
    let mut files: Vec<(&str, &str)> = names
        .iter()
        .map(|n| (n.as_str(), "*.c diff=cpp\n"))
        .collect();
    files.push(("a.c", "printk a\n"));
    let r = Remote::new(&files);
    let edits: Vec<(&str, &str)> = names
        .iter()
        .map(|n| (n.as_str(), "*.c diff=cpp\n*.h diff=cpp\n"))
        .collect();
    r.s.write(&r.client, &edits);
    r.s.write(&r.client, &[("z.c", "printk z\n")]);
    // A git that, like the system's, refuses a long argument list.
    let path = git_that_refuses(
        &r,
        "[ $# -gt 1100 ]",
        "fatal: cannot run git (Argument list too long)",
    );
    let out = r.tried(|| {
        (r.command(&r.addr, &r.client, &["-l", "printk"]))
            .env("PATH", &path)
            .output()
            .expect("spawn fmgrep")
    });
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\nz.c\n");
}

/// The served commit converts `*.txt` through a filter; the client's HEAD, a
/// later commit, dropped that and rewrote `a.txt`. That file differs from the
/// commit, so it is searched from the client's disk and the commit's
/// conversion of it is no reason to fall back: `b.c`, edited, is found too.
#[test]
fn a_file_of_the_skip_list_is_not_refused_for_the_served_commits_conversion() {
    let files = [
        (".gitattributes", "*.txt filter=up\n"),
        ("a.txt", "printk a\n"),
        ("b.c", "printk b\n"),
    ];
    let mut r = Remote::built(&[], &files, |_, _| {});
    r.s.git(&r.origin, &["rm", "-q", ".gitattributes"]);
    r.s.write(&r.origin, &[("a.txt", "printk a again\n")]);
    r.s.commit(&r.origin, "later");
    let url = format!("file://{}", r.origin.display());
    r.s.git(r.s.tmp.path(), &["clone", "-q", &url, "later"]);
    r.client = std::fs::canonicalize(r.s.path("later")).unwrap();
    r.s.git(&r.client, &["config", "filter.up.smudge", "cat"]);
    r.s.git(&r.client, &["config", "filter.up.clean", "cat"]);
    r.s.write(&r.client, &[("b.c", "printk b again\n")]);
    let out = r.search(&r.client, &["-l", "printk"]);
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.txt\nb.c\n");
}
