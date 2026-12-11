//! Which commit a `--store-docs` index records as served, on real git
//! repositories.

use crate::git::{Sandbox, commit_of, why_of};

const FILES: [(&str, &str); 3] = [
    ("a.c", "printk a\n"),
    ("dir/b.c", "printk b\n"),
    ("dir/c.h", "printk c\n"),
];

/// The one `note:` line of an index build's stderr.
fn note(stderr: &str) -> String {
    let notes: Vec<&str> = stderr.lines().filter(|l| l.starts_with("note:")).collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    notes[0].to_owned()
}

/// The reason in the note of a build that records no commit.
fn reason(stderr: &str) -> String {
    let note = note(stderr);
    note.strip_prefix("note: the index records no served commit (")
        .and_then(|w| w.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{note}"))
        .to_owned()
}

/// The index records no commit, and its manifest keeps the reason that the
/// note of its build gave, word for word, which `status` prints.
fn unrecorded(index: &std::path::Path, stderr: &str, name: &str) {
    assert_eq!(commit_of(index), None, "{name}");
    assert_eq!(why_of(index), Some(reason(stderr)), "{name}");
}

#[test]
fn a_clean_checkout_records_its_head() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let (index, stderr) = s.index(&repo, "idx");
    let head = s.head(&repo);
    assert_eq!(
        note(&stderr),
        format!("note: the index holds commit {head}")
    );
    assert_eq!(commit_of(&index), Some(head));
    assert_eq!(why_of(&index), None);
}

/// A change made to a checkout.
type Change = fn(&Sandbox, &std::path::Path);

#[test]
fn a_changed_checkout_records_no_commit() {
    let s = Sandbox::new();
    let cases: [(&str, Change, &str); 7] = [
        (
            "edited",
            |s, repo| s.write(repo, &[("a.c", "printk edited\n")]),
            "a.c differs from HEAD",
        ),
        (
            "untracked",
            |s, repo| s.write(repo, &[("new.c", "printk new\n")]),
            "new.c is not tracked by git",
        ),
        (
            "staged",
            |s, repo| {
                s.write(repo, &[("a.c", "printk staged\n")]);
                s.git(repo, &["add", "a.c"]);
            },
            "a.c differs from HEAD",
        ),
        (
            "gitlink",
            |s, repo| {
                let head = s.head(repo);
                let info = format!("160000,{head},sub");
                s.git(repo, &["update-index", "--add", "--cacheinfo", &info]);
                s.git(repo, &["commit", "-q", "-m", "sub"]);
                // A submodule not checked out: an empty directory.
                std::fs::create_dir(repo.join("sub")).unwrap();
            },
            "the checkout holds a submodule (sub)",
        ),
        // Files that git status does not see, absent from the tree.
        (
            "sparse",
            |s, repo| {
                s.git(repo, &["sparse-checkout", "set", "--no-cone", "/a.c"]);
            },
            "git hides changes to 2 files (assume-unchanged or skip-worktree)",
        ),
        (
            "skip-worktree",
            |s, repo| {
                s.git(repo, &["update-index", "--skip-worktree", "dir/b.c"]);
                std::fs::remove_file(repo.join("dir/b.c")).unwrap();
            },
            "git hides changes to 1 file (assume-unchanged or skip-worktree)",
        ),
        (
            "assume-unchanged",
            |s, repo| {
                s.git(repo, &["update-index", "--assume-unchanged", "dir/b.c"]);
                std::fs::remove_file(repo.join("dir/b.c")).unwrap();
            },
            "git hides changes to 1 file (assume-unchanged or skip-worktree)",
        ),
    ];
    for (name, change, why) in cases {
        let repo = s.repo(name, &FILES);
        change(&s, &repo);
        let (index, stderr) = s.index(&repo, &format!("idx-{name}"));
        let want = format!("note: the index records no served commit ({why})");
        assert_eq!(note(&stderr), want, "{name}");
        unrecorded(&index, &stderr, name);
    }
}

#[test]
fn only_the_top_of_a_checkout_records_a_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let (index, stderr) = s.index(&repo.join("dir"), "idx-dir");
    let want = format!(
        "note: the index records no served commit ({} is not the top of its git checkout, {})",
        repo.join("dir").display(),
        repo.display()
    );
    assert_eq!(note(&stderr), want);
    unrecorded(&index, &stderr, "");

    let plain = s.path("plain");
    s.write(&plain, &FILES);
    let (index, stderr) = s.index(&plain, "idx-plain");
    let plain = std::fs::canonicalize(plain).unwrap();
    let want = format!(
        "note: the index records no served commit ({} is in no git checkout)",
        plain.display()
    );
    assert_eq!(note(&stderr), want);
    unrecorded(&index, &stderr, "");

    let unborn = s.path("unborn");
    s.write(&unborn, &FILES);
    s.git(&unborn, &["init", "-q", "-b", "main"]);
    let (index, stderr) = s.index(&unborn, "idx-unborn");
    let want = "note: the index records no served commit (the checkout has no commit yet)";
    assert_eq!(note(&stderr), want);
    unrecorded(&index, &stderr, "unborn");
}

/// A file that git converts on checkout differs from its blob, though git
/// status shows no change: its stored text decides.
#[test]
fn a_converted_file_records_no_commit() {
    let s = Sandbox::new();
    let set: [(&str, &[&[&str]]); 2] = [
        ("crlf", &[&["config", "core.autocrlf", "true"]]),
        (
            "filter",
            &[
                &["config", "filter.up.smudge", "tr a-z A-Z"],
                &["config", "filter.up.clean", "tr A-Z a-z"],
            ],
        ),
    ];
    for (name, config) in set {
        let repo = s.repo(name, &FILES);
        s.write(&repo, &[(".gitattributes", "*.c filter=up\n")]);
        s.commit(&repo, "attributes");
        for args in config {
            s.git(&repo, args);
        }
        std::fs::remove_file(repo.join("a.c")).unwrap();
        s.git(&repo, &["checkout", "--", "a.c"]);
        assert_eq!(s.git(&repo, &["status", "--porcelain"]), "", "{name}");
        let (index, stderr) = s.index(&repo, &format!("idx-{name}"));
        let want = "note: the index records no served commit (a.c differs from its blob in HEAD)";
        assert_eq!(note(&stderr), want, "{name}");
        unrecorded(&index, &stderr, name);
    }
}

/// A file that the commit's own `.gitattributes` converts to CRLF is the
/// same in every checkout of the commit: the index records it. The same
/// attribute from `info/attributes` or a global attributes file is not the
/// commit's, and `ident` converts more than line endings.
#[test]
fn an_eol_attribute_of_the_commit_records_its_head() {
    let s = Sandbox::new();
    let checkout = |repo: &std::path::Path| {
        std::fs::remove_file(repo.join("run.bat")).unwrap();
        s.git(repo, &["checkout", "--", "run.bat"]);
        assert_eq!(
            std::fs::read(repo.join("run.bat")).unwrap(),
            b"echo a\r\nexit\r\n"
        );
        assert_eq!(s.git(repo, &["status", "--porcelain"]), "");
    };
    let no = |index: &std::path::Path, stderr: &str, name: &str| {
        assert_eq!(
            note(stderr),
            "note: the index records no served commit (run.bat differs from its blob in HEAD)",
            "{name}"
        );
        unrecorded(index, stderr, name);
    };
    for (name, line, yes) in [
        ("eol", "*.bat eol=crlf\n", true),
        ("text", "*.bat text eol=crlf\n", true),
        ("ident", "*.bat eol=crlf ident\n", false),
    ] {
        let repo = s.repo(name, &FILES);
        s.write(
            &repo,
            &[("run.bat", "echo a\nexit\n"), (".gitattributes", line)],
        );
        s.commit(&repo, "attributes");
        checkout(&repo);
        let (index, stderr) = s.index(&repo, &format!("idx-{name}"));
        // A git before 2.40 cannot ask the commit's attributes: it refuses.
        if yes && s.has_check_attr_source() {
            assert_eq!(commit_of(&index), Some(s.head(&repo)), "{name}: {stderr}");
        } else {
            no(&index, &stderr, name);
        }
    }
    let plain = s.repo("plain", &FILES);
    s.write(&plain, &[("run.bat", "echo a\nexit\n")]);
    s.commit(&plain, "bat");
    for (name, dir, rel) in [
        ("info", &plain, ".git/info/attributes"),
        ("global", &s.path("config"), "git/attributes"),
    ] {
        s.write(dir, &[(rel, "*.bat eol=crlf\n")]);
        checkout(&plain);
        let (index, stderr) = s.index(&plain, &format!("idx-{name}"));
        no(&index, &stderr, name);
        std::fs::remove_file(dir.join(rel)).unwrap();
    }
}

/// Under `text=auto eol=crlf`, a blob that git's heuristic calls binary (a
/// lone CR) is checked out as it is: the commit is recorded.
#[test]
fn a_blob_git_calls_binary_under_text_auto_records_the_commit() {
    let s = Sandbox::new();
    if !s.has_check_attr_source() {
        return;
    }
    let repo = s.repo("auto", &FILES);
    s.write(
        &repo,
        &[
            ("run.bat", "a\rb\nc\n"),
            (".gitattributes", "*.bat text=auto eol=crlf\n"),
        ],
    );
    s.commit(&repo, "attributes");
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let (index, stderr) = s.index(&repo, "idx-auto");
    assert_eq!(commit_of(&index), Some(s.head(&repo)), "{stderr}");
}

/// A file committed under the commit's own `eol=crlf` and never checked
/// out again holds LF here and CRLF in every clone, while git status is
/// clean: the index records no commit, so that clients warn. `-text`
/// and the legacy `-crlf` convert nothing, and an attribute in
/// `info/attributes` that can convert a file (not `diff=cpp`) makes the
/// reason an honest "cannot tell".
#[test]
fn a_file_left_with_lf_under_eol_crlf_records_no_commit() {
    let s = Sandbox::new();
    let lf = "run.bat holds LF where a clone of HEAD holds CRLF (eol=crlf)";
    let cannot = "cannot tell whether a clone writes CRLF where HEAD's attributes \
                  say eol=crlf (info/attributes may convert files)";
    // A git before 2.40 has no `check-attr --source`: nothing is fixed by
    // the commit's attributes, and the reason says so.
    let source = s.has_check_attr_source();
    let old = "cannot tell whether a clone writes CRLF where HEAD's attributes \
               say eol=crlf (`git check-attr --source` (git 2.40) failed (git failed: ";
    for (name, line, info, why) in [
        ("eol", "*.bat eol=crlf\n", "", Some(lf)),
        (
            "macro",
            "[attr]win text eol=crlf\n*.bat win\n",
            "",
            Some(lf),
        ),
        ("auto", "*.bat text=auto eol=crlf\n", "", Some(lf)),
        ("binary", "*.bat -text eol=crlf\n", "", None),
        ("legacy", "*.bat -crlf eol=crlf\n", "", None),
        ("override", "*.bat text -crlf eol=crlf\n", "", Some(lf)),
        // `text=input` is a text value: the legacy `-crlf` is not read, so
        // the file is not binary.
        (
            "input-legacy",
            "*.bat text=input -crlf eol=crlf\n",
            "",
            Some(lf),
        ),
        ("input", "*.bat text=input eol=crlf\n", "", Some(lf)),
        ("empty", "a.c filter=\n*.bat eol=crlf\n", "", Some(lf)),
        ("comment", "# never crlf here\n", "", None),
        ("info", "*.bat eol=crlf\n", "*.c text\n", Some(cannot)),
        (
            "info-macro",
            "*.bat eol=crlf\n",
            "[attr]x -diff\n",
            Some(cannot),
        ),
        ("info-diff", "*.bat eol=crlf\n", "*.c diff=cpp\n", Some(lf)),
        // A macro of HEAD's own `.gitattributes`, used from info/attributes.
        (
            "info-head-macro",
            "[attr]plain -text\n*.bat eol=crlf\n",
            "*.bat plain\n",
            Some(cannot),
        ),
        // A comment with leading blanks, which git skips, converts nothing.
        (
            "info-blank-comment",
            "*.nothing eol=crlf\n",
            "  # *.c text\n",
            None,
        ),
        // A macro defined after blanks in HEAD's own file is still a macro.
        (
            "info-head-macro-blank",
            " [attr]plain -text\n*.bat eol=crlf\n",
            "*.bat plain\n",
            Some(cannot),
        ),
    ] {
        let repo = s.repo(name, &FILES);
        s.write(
            &repo,
            &[("run.bat", "echo a\r\nexit\n"), (".gitattributes", line)],
        );
        s.commit(&repo, "attributes");
        s.write(&repo, &[("run.bat", "echo a\nexit\n")]);
        s.git(&repo, &["add", "run.bat"]);
        s.commit(&repo, "lf");
        s.write(&repo, &[(".git/info/attributes", info)]);
        assert_eq!(s.git(&repo, &["status", "--porcelain"]), "", "{name}");
        let why = if source || name == "comment" || why == Some(cannot) {
            why
        } else {
            Some(old)
        };
        let (index, stderr) = s.index(&repo, &format!("idx-{name}"));
        let Some(why) = why else {
            assert_eq!(commit_of(&index), Some(s.head(&repo)), "{name}: {stderr}");
            continue;
        };
        let want = format!("note: the index records no served commit ({why}");
        if why == old {
            // Git's own words follow.
            assert!(note(&stderr).starts_with(&want), "{name}: {stderr}");
        } else {
            assert_eq!(note(&stderr), format!("{want})"), "{name}");
        }
        unrecorded(&index, &stderr, name);
    }
}

/// A `git check-attr` that fails says why in the note, whatever the git:
/// not that git is too old.
#[test]
fn a_check_attr_that_fails_gives_gits_reason() {
    let s = Sandbox::new();
    let repo = s.repo("r", &FILES);
    s.write(
        &repo,
        &[
            ("run.bat", "echo a\r\nexit\n"),
            (".gitattributes", "*.bat eol=crlf\n"),
        ],
    );
    s.commit(&repo, "attributes");
    s.write(&repo, &[("run.bat", "echo a\nexit\n")]);
    s.git(&repo, &["add", "run.bat"]);
    s.commit(&repo, "lf");
    let path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let bin = s.path("shim");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = check-attr ]; then\n    \
         echo 'fatal: unable to read tree (simulated)' >&2\n    exit 128\n  fi\ndone\n\
         exec {} \"$@\"\n",
        real.display()
    );
    std::fs::write(bin.join("git"), script).unwrap();
    let mut mode = std::fs::metadata(bin.join("git")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(bin.join("git"), mode).unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    let index = s.path("idx");
    let out = s
        .fmgrep(&repo)
        .env("PATH", path.unwrap())
        .args(["index", "--store-docs", ".", "--output"])
        .arg(&index)
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    let why = note(&stderr);
    assert!(
        why.contains("fatal: unable to read tree (simulated)") && !why.contains("needs git 2.40"),
        "{why}"
    );
    unrecorded(&index, &stderr, "shim");
}

/// An ignore rule that a checkout of the commit would not have: an
/// untracked ignore file in the tree, or a pattern above it (in an
/// `.ignore` or `.rgignore`, not a `.gitignore`), in the global excludes
/// file, or in `info/exclude` (of a linked worktree too) that hides a file
/// of the commit. Comments alone are no rule.
#[test]
fn an_ignore_rule_from_outside_records_no_commit() {
    let s = Sandbox::new();
    let no = |repo: &std::path::Path, name: &str, why: String| {
        let (index, stderr) = s.index(repo, &format!("idx-{name}"));
        let want = format!("note: the index records no served commit ({why})");
        assert_eq!(note(&stderr), want, "{name}");
        unrecorded(&index, &stderr, name);
    };
    let outside = |path: &std::path::Path, hidden: &str| {
        format!(
            "the ignore file {} outside the checkout hides {hidden}",
            path.display()
        )
    };
    let yes = |repo: &std::path::Path, name: &str| {
        let (index, stderr) = s.index(repo, &format!("idx-{name}"));
        assert_eq!(commit_of(&index), Some(s.head(repo)), "{name}: {stderr}");
    };

    let repo = s.repo("untracked", &FILES);
    s.write(&repo, &[("dir/.ignore", "*.h\n")]);
    no(
        &repo,
        "untracked",
        "the ignore file dir/.ignore is not tracked by git".into(),
    );

    let repo = s.repo("parent/repo", &FILES);
    let parent = std::fs::canonicalize(s.path("parent")).unwrap();
    s.write(&parent, &[(".ignore", "# a comment\n\n")]);
    let (index, _) = s.index(&repo, "idx-comment");
    assert_eq!(commit_of(&index), Some(s.head(&repo)));
    s.write(&parent, &[(".ignore", "*.h\n")]);
    no(
        &repo,
        "parent",
        outside(&repo.join("../.ignore"), "dir/c.h"),
    );

    // A repository around the checkout: rg and git stop at the top of the
    // checkout, so its `.gitignore` and `info/exclude` are no rule here,
    // but an `.rgignore` is.
    let repo = s.repo("around/repo", &FILES);
    let around = std::fs::canonicalize(s.path("around")).unwrap();
    s.git(&around, &["init", "-q"]);
    s.write(
        &around,
        &[(".gitignore", "*.h\n"), (".git/info/exclude", "*.c\n")],
    );
    let (index, _) = s.index(&repo, "idx-around-clean");
    assert_eq!(commit_of(&index), Some(s.head(&repo)));
    s.write(&around, &[(".rgignore", "*.h\n")]);
    no(
        &repo,
        "around",
        outside(&repo.join("../.rgignore"), "dir/c.h"),
    );

    // A pattern that matches no file of the commit changes nothing, however
    // it is written; one that hides a file of it is a rule.
    let repo = s.repo("named/repo", &FILES);
    let named = std::fs::canonicalize(s.path("named")).unwrap();
    s.write(&named, &[(".ignore", "!/repo/\n/other/x.c\n/repo/../y\n")]);
    yes(&repo, "named-dots");
    s.write(&named, &[(".ignore", "!/repo/\n/repo\n/other/x.c\n")]);
    yes(&repo, "named-clean");
    s.write(&named, &[(".ignore", "!/repo/dir/\n")]);
    yes(&repo, "named");
    // A brace is an alternation to rg.
    s.write(&named, &[(".ignore", "/{repo,zz}/dir/\n")]);
    no(
        &repo,
        "named-braces",
        outside(&repo.join("../.ignore"), "dir/b.c"),
    );
    s.write(&named, &[(".ignore", "/re{po}/y\n")]);
    yes(&repo, "named-brace");

    let repo = s.repo("exclude", &FILES);
    s.write(&repo, &[(".git/info/exclude", "*.h\n")]);
    no(
        &repo,
        "exclude",
        outside(&repo.join(".git/info/exclude"), "dir/c.h"),
    );

    let repo = s.repo("main", &FILES);
    let tree = s.path("linked");
    s.git(
        &repo,
        &["worktree", "add", "-q", &tree.display().to_string()],
    );
    let tree = std::fs::canonicalize(tree).unwrap();
    let (index, _) = s.index(&tree, "idx-linked-clean");
    assert_eq!(commit_of(&index), Some(s.head(&repo)));
    s.write(&repo, &[(".git/info/exclude", "*.h\n")]);
    no(
        &tree,
        "linked",
        outside(&repo.join(".git/info/exclude"), "dir/c.h"),
    );

    let repo = s.repo("global", &FILES);
    s.write(&s.path("config"), &[("git/ignore", "*.h\n")]);
    no(
        &repo,
        "global",
        outside(&s.path("config/git/ignore"), "dir/c.h"),
    );

    // The file whose rule decides is the one named: an `.ignore` above
    // outranks `info/exclude`, which outranks the global file.
    let global = s.path("config/git/ignore");
    std::fs::remove_file(&global).unwrap();
    let repo = s.repo("both/repo", &FILES);
    let both = std::fs::canonicalize(s.path("both")).unwrap();
    s.write(&both, &[(".ignore", "*.h\n")]);
    s.write(&repo, &[(".git/info/exclude", "*.h\n")]);
    no(&repo, "both", outside(&repo.join("../.ignore"), "dir/c.h"));
    // A pattern that names the checkout, or an ancestor of it, applies to
    // no file of it: the global file is the one that hides.
    let repo = s.repo("names/repo", &FILES);
    let names = std::fs::canonicalize(s.path("names")).unwrap();
    s.write(&names, &[(".ignore", "/repo/\n*.zzz\n")]);
    s.write(&s.path("config"), &[("git/ignore", "*.h\n")]);
    no(&repo, "names", outside(&global, "dir/c.h"));
    // The nearest directory first, and `.rgignore` before `.ignore` in one.
    std::fs::remove_file(&global).unwrap();
    let repo = s.repo("far/mid/repo", &FILES);
    let far = std::fs::canonicalize(s.path("far")).unwrap();
    s.write(&far, &[(".ignore", "*.h\n"), ("mid/.ignore", "*.h\n")]);
    no(&repo, "far", outside(&repo.join("../.ignore"), "dir/c.h"));
    let repo = s.repo("rg/repo", &FILES);
    let rg = std::fs::canonicalize(s.path("rg")).unwrap();
    s.write(&rg, &[(".ignore", "*.h\n"), (".rgignore", "*.h\n")]);
    no(&repo, "rg", outside(&repo.join("../.rgignore"), "dir/c.h"));
}

/// An ignore file outside the checkout refuses the commit only when it
/// changes whether the walk skips a file of the commit: a pattern that
/// matches nothing, or only an untracked file, changes nothing.
#[test]
fn an_outside_pattern_refuses_only_a_hidden_tracked_file() {
    // Where each kind of outside ignore file lives, from the sandbox and the
    // repository (which sits in `parent`).
    type Place = fn(&Sandbox, &std::path::Path) -> std::path::PathBuf;
    let places: [(&str, Place); 3] = [
        ("global", |s, _| s.path("config/git/ignore")),
        ("exclude", |_, repo| repo.join(".git/info/exclude")),
        ("above", |_, repo| repo.join("../.ignore")),
    ];
    // The pattern, an untracked file it matches, and the file it hides.
    let cases = [
        ("nothing", "*.zzz\n", None, None),
        ("untracked", "*.log\n", Some("x.log"), None),
        ("tracked", "*.h\n", None, Some("dir/c.h")),
        ("directory", "dir/\n", None, Some("dir/b.c")),
        ("directory-untracked", "build/\n", Some("build/x"), None),
    ];
    for (kind, place) in places {
        let s = Sandbox::new();
        let repo = s.repo("parent/repo", &FILES);
        let file = place(&s, &repo);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for (case, pattern, untracked, hidden) in cases {
            std::fs::write(&file, pattern).unwrap();
            if let Some(path) = untracked {
                s.write(&repo, &[(path, "printk x\n")]);
            }
            let name = format!("{kind}-{case}");
            let (index, stderr) = s.index(&repo, &format!("idx-{case}"));
            match hidden {
                None => assert_eq!(commit_of(&index), Some(s.head(&repo)), "{name}: {stderr}"),
                Some(hidden) => {
                    let why = format!(
                        "the ignore file {} outside the checkout hides {hidden}",
                        file.display()
                    );
                    let want = format!("note: the index records no served commit ({why})");
                    assert_eq!(note(&stderr), want, "{name}");
                    unrecorded(&index, &stderr, &name);
                }
            }
            if let Some(path) = untracked {
                let top = path.split('/').next().unwrap();
                let target = repo.join(top);
                let _ = std::fs::remove_file(&target).or_else(|_| std::fs::remove_dir_all(&target));
            }
        }
    }
}

/// A negated pattern outside the checkout: the tracked `.gitignore` that
/// hides `dir/c.h` (git still tracks it) wins over the global file and
/// `info/exclude`, so their negation changes nothing; an `.ignore` above
/// the checkout wins over it, and the walk lists the file.
#[test]
fn a_negated_outside_pattern_refuses_only_when_it_wins() {
    let ignored = |s: &Sandbox| {
        let repo = s.repo("parent/repo", &FILES);
        s.write(&repo, &[(".gitignore", "*.h\n")]);
        s.commit(&repo, "ignore headers");
        repo
    };
    let s = Sandbox::new();
    let repo = ignored(&s);
    let (index, stderr) = s.index(&repo, "idx-none");
    assert_eq!(commit_of(&index), Some(s.head(&repo)), "{stderr}");

    s.write(&s.path("config"), &[("git/ignore", "!dir/c.h\n")]);
    s.write(&repo, &[(".git/info/exclude", "!*.h\n")]);
    let (index, stderr) = s.index(&repo, "idx-lower");
    assert_eq!(commit_of(&index), Some(s.head(&repo)), "{stderr}");

    let above = repo.join("../.ignore");
    s.write(&s.path("parent"), &[(".ignore", "!*.h\n")]);
    let (index, stderr) = s.index(&repo, "idx-above");
    let why = format!(
        "the ignore file {} outside the checkout re-includes dir/c.h",
        above.display()
    );
    assert_eq!(
        note(&stderr),
        format!("note: the index records no served commit ({why})")
    );
    unrecorded(&index, &stderr, "above");
}

/// The build time that `index` reports counts the check of the served
/// commit: with a git that waits a second before it reads the blobs, it
/// is a second or more.
#[test]
fn the_build_time_counts_the_check_of_the_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let path = wrapped_git(&s, "[ \"$3\" = cat-file ] && sleep 1\n");
    let output = s.path("idx").display().to_string();
    let out = s
        .fmgrep(&repo)
        .env("PATH", path)
        .args(["index", "--store-docs", "--json", ".", "--output", &output])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let us = summary["build_time_us"].as_u64().unwrap();
    assert!(us >= 1_000_000, "{us}");
    assert_eq!(commit_of(&s.path("idx")), Some(s.head(&repo)));
}

/// An index that reads the tree records no commit and says nothing of one.
#[test]
fn a_plain_index_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let output = s.path("idx").display().to_string();
    let out = s.run(&repo, &["index", ".", "--output", &output]);
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("note:"));
    assert_eq!(commit_of(&s.path("idx")), None);
    assert_eq!(why_of(&s.path("idx")), None);
}

const REQUIRE: &str = "--require-served-commit";

/// `index --store-docs` of `dir` into the sandbox's `name`, with `flags`,
/// and with `PATH` set to `path` if given: its exit code and stderr.
fn build(
    s: &Sandbox,
    dir: &std::path::Path,
    name: &str,
    flags: &[&str],
    path: Option<&str>,
) -> (Option<i32>, String) {
    let output = s.path(name).display().to_string();
    let mut cmd = s.fmgrep(dir);
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    cmd.args(["index", "--store-docs", ".", "--output", &output]);
    let out = cmd.args(flags).output().unwrap();
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

/// The reason why the index of `dir` records no served commit, as the
/// note of a build without [`REQUIRE`] gives it. With [`REQUIRE`], the
/// build fails with the same reason in an error, exits 2 and leaves no
/// index. Where `early`, it fails before the walk reads a file: an
/// unreadable file in the tree, which stops any walk, changes nothing,
/// and the error is all it prints.
fn required(
    s: &Sandbox,
    dir: &std::path::Path,
    name: &str,
    path: Option<&str>,
    early: bool,
) -> String {
    // The state of a wrapped git.
    let reset = || {
        let _ = std::fs::remove_file(s.path("seen"));
    };
    reset();
    let (code, stderr) = build(s, dir, &format!("idx-{name}"), &[], path);
    assert_eq!(code, Some(0), "{name}: {stderr}");
    let why = reason(&stderr);
    unrecorded(&s.path(&format!("idx-{name}")), &stderr, name);
    let error = format!("error: the index cannot record its served commit: {why}\n");
    let mut runs = vec![format!("req-{name}")];
    if early {
        let unread = dir.join("unread.c");
        std::fs::write(&unread, "printk unread\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o000);
        std::fs::set_permissions(&unread, mode).unwrap();
        runs.push(format!("req-unread-{name}"));
    }
    for run in runs {
        reset();
        let (code, stderr) = build(s, dir, &run, &[REQUIRE], path);
        assert_eq!(code, Some(2), "{run}: {stderr}");
        match early {
            true => assert_eq!(stderr, error, "{run}"),
            false => {
                assert!(stderr.ends_with(&error), "{run}: {stderr}");
                assert!(!stderr.contains("note:"), "{run}: {stderr}");
            }
        }
        assert!(!s.path(&run).exists(), "{run}");
    }
    why
}

/// Every reason that git alone can tell, before the walk: with
/// `--require-served-commit` the build fails on it before it reads a file.
#[test]
fn a_required_commit_fails_before_the_walk() {
    let s = Sandbox::new();
    let outside = |path: &std::path::Path| {
        format!(
            "the ignore file {} outside the checkout hides dir/c.h",
            path.display()
        )
    };

    let plain = s.path("plain");
    s.write(&plain, &FILES);
    let plain = std::fs::canonicalize(plain).unwrap();
    let why = format!("{} is in no git checkout", plain.display());
    assert_eq!(required(&s, &plain, "plain", None, true), why);

    let repo = s.repo("nogit", &FILES);
    std::fs::create_dir(s.path("empty")).unwrap();
    let empty = s.path("empty").display().to_string();
    let enoent = std::io::Error::from_raw_os_error(2);
    let why = format!("cannot run git ({enoent})");
    assert_eq!(required(&s, &repo, "nogit", Some(&empty), true), why);

    let repo = s.repo("sub", &FILES);
    let dir = repo.join("dir");
    let why = format!(
        "{} is not the top of its git checkout, {}",
        dir.display(),
        repo.display()
    );
    assert_eq!(required(&s, &dir, "dir", None, true), why);

    let unborn = s.path("unborn");
    s.write(&unborn, &FILES);
    s.git(&unborn, &["init", "-q", "-b", "main"]);
    let why = "the checkout has no commit yet";
    assert_eq!(required(&s, &unborn, "unborn", None, true), why);

    let repo = s.repo("edited", &FILES);
    s.write(&repo, &[("a.c", "printk edited\n")]);
    let why = "a.c differs from HEAD";
    assert_eq!(required(&s, &repo, "edited", None, true), why);

    let repo = s.repo("nohead", &FILES);
    let path = wrapped_git(&s, "[ \"$3\" = status ] && exit 0\n");
    let why = "git status gave no HEAD";
    assert_eq!(required(&s, &repo, "nohead", Some(&path), true), why);

    let repo = s.repo("sparse", &FILES);
    s.git(&repo, &["sparse-checkout", "set", "--no-cone", "/a.c"]);
    let why = "git hides changes to 2 files (assume-unchanged or skip-worktree)";
    assert_eq!(required(&s, &repo, "sparse", None, true), why);

    let repo = s.repo("gitlink", &FILES);
    let info = format!("160000,{},sub", s.head(&repo));
    s.git(&repo, &["update-index", "--add", "--cacheinfo", &info]);
    s.git(&repo, &["commit", "-q", "-m", "sub"]);
    std::fs::create_dir(repo.join("sub")).unwrap();
    let why = "the checkout holds a submodule (sub)";
    assert_eq!(required(&s, &repo, "gitlink", None, true), why);

    let repo = s.repo("parent/repo", &FILES);
    s.write(&s.path("parent"), &[(".ignore", "*.h\n")]);
    let why = outside(&repo.join("../.ignore"));
    assert_eq!(required(&s, &repo, "parent", None, true), why);

    let repo = s.repo("exclude", &FILES);
    s.write(&repo, &[(".git/info/exclude", "*.h\n")]);
    let why = outside(&repo.join(".git/info/exclude"));
    assert_eq!(required(&s, &repo, "exclude", None, true), why);

    let repo = s.repo("global", &FILES);
    s.write(&s.path("config"), &[("git/ignore", "*.h\n")]);
    let why = outside(&s.path("config/git/ignore"));
    assert_eq!(required(&s, &repo, "global", None, true), why);
}

/// Every reason that only the walk or the built index shows: with
/// `--require-served-commit` the build fails on it after the build, and
/// removes what it wrote.
#[test]
fn a_required_commit_fails_after_the_build() {
    let s = Sandbox::new();

    let repo = s.repo("untracked", &FILES);
    s.write(&repo, &[("new.c", "printk new\n")]);
    let why = "new.c is not tracked by git";
    assert_eq!(required(&s, &repo, "untracked", None, false), why);

    // Without symlinks, git checks a link out as a file of its target.
    let repo = s.repo("link", &FILES);
    std::os::unix::fs::symlink("a.c", repo.join("link.c")).unwrap();
    s.commit(&repo, "link");
    s.git(&repo, &["config", "core.symlinks", "false"]);
    std::fs::remove_file(repo.join("link.c")).unwrap();
    s.git(&repo, &["checkout", "--", "link.c"]);
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let why = "link.c is not a regular file of HEAD";
    assert_eq!(required(&s, &repo, "link", None, false), why);

    let repo = s.repo("crlf", &FILES);
    s.git(&repo, &["config", "core.autocrlf", "true"]);
    std::fs::remove_file(repo.join("a.c")).unwrap();
    s.git(&repo, &["checkout", "--", "a.c"]);
    let why = "a.c differs from its blob in HEAD";
    assert_eq!(required(&s, &repo, "crlf", None, false), why);

    let extra = [
        ("nul.c", "printk Z\n"),
        (".gitattributes", "nul.c filter=nul\n"),
    ];
    let repo = s.repo("nul", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.nul.smudge", "tr Z '\\000'"]);
    s.git(&repo, &["config", "filter.nul.clean", "tr '\\000' Z"]);
    std::fs::remove_file(repo.join("nul.c")).unwrap();
    s.git(&repo, &["checkout", "--", "nul.c"]);
    let why = "nul.c differs from its blob in HEAD";
    assert_eq!(required(&s, &repo, "nul", None, false), why);

    let repo = s.repo("ignore", &FILES);
    s.write(&repo, &[("dir/.ignore", "*.h\n")]);
    let why = "the ignore file dir/.ignore is not tracked by git";
    assert_eq!(required(&s, &repo, "ignore", None, false), why);

    let extra = [
        ("dir/.ignore", "*.x\n"),
        (".gitattributes", ".ignore filter=up\n"),
    ];
    let repo = s.repo("converted", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.up.smudge", "tr x h"]);
    s.git(&repo, &["config", "filter.up.clean", "tr h x"]);
    std::fs::remove_file(repo.join("dir/.ignore")).unwrap();
    s.git(&repo, &["checkout", "--", "dir/.ignore"]);
    let why = "the ignore file dir/.ignore differs from its blob in HEAD";
    assert_eq!(required(&s, &repo, "converted", None, false), why);

    // The first git status edits dir/.ignore after it ran; the second
    // restores it before it runs.
    let repo = s.repo("rules", &[&FILES[..], &[("dir/.ignore", "*.x\n")]].concat());
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && printf '*.x\\n' > \"$2/dir/.ignore\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; printf '*.h\\n' > \"$2/dir/.ignore\"; exit $code\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let path = wrapped_git(&s, &body);
    let why = "the ignore file dir/.ignore changed during the build";
    assert_eq!(required(&s, &repo, "rules", Some(&path), false), why);

    // The first git status moves dir/b.c away after it ran; the second
    // puts it back before it runs.
    let repo = s.repo("moved", &FILES);
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && mv '{away}' \"$2/dir/b.c\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/dir/b.c\" '{away}'; exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        away = s.path("away.c").display()
    );
    let path = wrapped_git(&s, &body);
    let why = "dir/b.c of HEAD is missing from the index";
    assert_eq!(required(&s, &repo, "moved", Some(&path), false), why);

    // An ignore file edited before the walk read it, and restored with the
    // same size and time before the second git status ran.
    let repo = s.repo(
        "restored",
        &[&FILES[..], &[("dir/.ignore", "*.x\n")]].concat(),
    );
    let (reference, ignore) = (s.path("reference"), "\"$2/dir/.ignore\"");
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && printf '*.x\\n' > {ignore} && touch -r '{reference}' {ignore} && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; cp -p {ignore} '{reference}'\n\
           printf 'b.c\\n' > {ignore} && touch -r '{reference}' {ignore}; exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        reference = reference.display()
    );
    let path = wrapped_git(&s, &body);
    let why = "dir/b.c of HEAD is missing from the index";
    assert_eq!(required(&s, &repo, "restored", Some(&path), false), why);

    // A tracked file that the root .gitignore ignores, added by force.
    let forced = |name: &str| {
        let repo = s.repo(name, &[&FILES[..], &[(".gitignore", "*.log\n")]].concat());
        s.write(&repo, &[("dir/a.log", "printk log\n")]);
        s.git(&repo, &["add", "-f", "dir/a.log"]);
        s.commit(&repo, "log");
        repo
    };

    // An untracked .git folder made after the first git status ends the
    // reach of the root .gitignore in its folder: the walk indexes dir/a.log.
    let repo = forced("nested");
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && rmdir \"$2/dir/.git\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mkdir \"$2/dir/.git\"; exit $code\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let path = wrapped_git(&s, &body);
    let why = "dir/a.log is indexed, though HEAD's rules leave it out";
    assert_eq!(required(&s, &repo, "nested", Some(&path), false), why);

    // A tracked .gitignore away during the walk lets it index dir/a.log.
    let repo = forced("gitignore");
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && mv '{away}' \"$2/.gitignore\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/.gitignore\" '{away}'; exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        away = s.path("away.gitignore").display()
    );
    let path = wrapped_git(&s, &body);
    let why = "dir/a.log is indexed, though HEAD's rules leave it out";
    assert_eq!(required(&s, &repo, "gitignore", Some(&path), false), why);

    // A tracked .jj away during the walk: a folder that holds one is the
    // top of a repository to the walk, so the root .gitignore stops there
    // and it indexes sub/x.log.
    for (name, jj) in [("jj", "sub/.jj"), ("jjdir", "sub/.jj/repo/x")] {
        let extra = [
            (".gitignore", "*.log\n"),
            (jj, "jj\n"),
            ("sub/x.log", "printk x\n"),
        ];
        let repo = s.repo(name, &[&FILES[..], &extra].concat());
        s.git(&repo, &["add", "-f", "sub/x.log"]);
        s.commit(&repo, "jj");
        let away = s.path(&format!("away-{name}")).display().to_string();
        let body = format!(
            "if [ \"$3\" = status ]; then\n\
               [ -e '{seen}' ] && mv '{away}' \"$2/sub/.jj\" && exec \"$real\" \"$@\"\n\
               \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/sub/.jj\" '{away}'; exit $code\n\
             fi\n",
            seen = s.path(&format!("seen-{name}")).display()
        );
        let path = wrapped_git(&s, &body);
        let why = "sub/x.log of HEAD is missing from the index";
        assert_eq!(required(&s, &repo, name, Some(&path), false), why);
    }

    // The second git status commits first.
    let repo = s.repo("head", &FILES);
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && \"$real\" -C \"$2\" commit -q --allow-empty -m moved\n\
           touch '{seen}'\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let path = wrapped_git(&s, &body);
    let why = "HEAD moved during the build";
    assert_eq!(required(&s, &repo, "head", Some(&path), false), why);

    let repo = s.repo("corrupt", &FILES);
    let oid = s.git(&repo, &["rev-parse", "HEAD:a.c"]);
    let object = repo
        .join(".git/objects")
        .join(&oid[..2])
        .join(oid[2..].trim());
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(&object, mode).unwrap();
    std::fs::write(&object, "not an object").unwrap();
    let why = required(&s, &repo, "corrupt", None, false);
    assert!(why.starts_with("git failed: "), "{why}");
}

/// A clean checkout with `--require-served-commit` records its commit and
/// prints what it prints without the flag.
#[test]
fn a_required_commit_of_a_clean_checkout_is_recorded() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let (code, plain) = build(&s, &repo, "idx-plain", &[], None);
    assert_eq!(code, Some(0), "{plain}");
    let (code, required) = build(&s, &repo, "idx", &[REQUIRE], None);
    assert_eq!(code, Some(0), "{required}");
    assert_eq!(required, plain);
    assert_eq!(
        required,
        format!("note: the index holds commit {}\n", s.head(&repo))
    );
    assert_eq!(commit_of(&s.path("idx")), Some(s.head(&repo)));
}

/// Only a `--store-docs` index records a served commit, so the flag
/// without it is a usage error, and nothing is built.
#[test]
fn a_required_commit_needs_store_docs() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let output = s.path("idx").display().to_string();
    let out = s.run(&repo, &["index", REQUIRE, ".", "--output", &output]);
    assert_eq!(out.status.code(), Some(2));
    let want = "error: --require-served-commit needs --store-docs: only a --store-docs \
                index records a served commit\n";
    assert_eq!(String::from_utf8(out.stderr).unwrap(), want);
    assert!(!s.path("idx").exists());
}

/// A build that `--require-served-commit` stops before the walk leaves an
/// older index at its output as it was.
#[test]
fn a_required_commit_keeps_an_older_index() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let (_, stderr) = s.index(&repo, "idx");
    let head = s.head(&repo);
    assert_eq!(
        note(&stderr),
        format!("note: the index holds commit {head}")
    );
    let manifest = std::fs::read(s.path("idx/manifest.bin")).unwrap();
    s.write(&repo, &[("a.c", "printk edited\n")]);
    let (code, stderr) = build(&s, &repo, "idx", &[REQUIRE], None);
    assert_eq!(code, Some(2), "{stderr}");
    let want = "error: the index cannot record its served commit: a.c differs from HEAD\n";
    assert_eq!(stderr, want);
    assert_eq!(std::fs::read(s.path("idx/manifest.bin")).unwrap(), manifest);
    assert_eq!(commit_of(&s.path("idx")), Some(head));
}

/// A `PATH` whose first `git` is a shell script that runs `body`, then the
/// real git, `$real`, with the same arguments: `-C`, the directory, then
/// git's own.
fn wrapped_git(s: &Sandbox, body: &str) -> String {
    let path = std::env::var("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    let script = format!(
        "#!/bin/sh\nreal='{}'\n{body}exec \"$real\" \"$@\"\n",
        real.display()
    );
    s.write(&s.path("wrapped"), &[("git", &script)]);
    let wrapped = s.path("wrapped/git");
    let mut mode = std::fs::metadata(&wrapped).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(&wrapped, mode).unwrap();
    format!("{}:{path}", s.path("wrapped").display())
}

/// The index of `repo` built with `PATH` set to `path`: its stderr.
fn index_with(s: &Sandbox, repo: &std::path::Path, path: &str) -> String {
    let output = s.path("idx").display().to_string();
    let out = s
        .fmgrep(repo)
        .env("PATH", path)
        .args(["index", "--store-docs", ".", "--output", &output])
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    stderr
}

/// The stored files are compared with the blobs of HEAD's tree, not with
/// git's index, which can change after git status: a file edited for the
/// walk, restored for git status, then staged as the walk read it.
#[test]
fn a_file_staged_after_git_status_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    // The first git status edits a.c after it ran, and the walk reads the
    // edit; the second restores a.c before it runs; git ls-tree, the
    // next git, stages the edit.
    let body = format!(
        "edit() {{ printf 'printk staged\\n' > \"$2/a.c\"; }}\n\
         case \"$3 $4\" in\n\
         'status '*)\n\
           [ -e '{seen}' ] && printf 'printk a\\n' > \"$2/a.c\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; edit \"$@\"; exit $code ;;\n\
         'ls-tree -r') edit \"$@\"; \"$real\" -C \"$2\" add a.c ;;\n\
         esac\n",
        seen = s.path("seen").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    assert_eq!(s.git(&repo, &["diff", "--cached", "--name-only"]), "a.c\n");
    let want = "note: the index records no served commit (a.c differs from its blob in HEAD)";
    assert_eq!(note(&stderr), want);
    unrecorded(&s.path("idx"), &stderr, "");
}

/// A file moved away from the walk and put back before the second git
/// status is missing from the index, though git status shows no change:
/// HEAD has a file the index lacks.
#[test]
fn a_file_moved_away_from_the_walk_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let away = s.path("away.c").display().to_string();
    // The first git status moves dir/b.c away after it ran; the second
    // puts it back before it runs.
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && mv '{away}' \"$2/dir/b.c\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/dir/b.c\" '{away}'; exit $code\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let want =
        "note: the index records no served commit (dir/b.c of HEAD is missing from the index)";
    assert_eq!(note(&stderr), want);
    unrecorded(&s.path("idx"), &stderr, "");
}

/// A cookie in the root of a linked worktree or a checkout with a symlink
/// to its git directory changes the root's stamp, and so do an untracked
/// file or folder made after the walk: the index still holds HEAD exactly.
#[test]
fn a_cookie_file_in_the_root_records_the_commit() {
    for linked in [true, false] {
        let s = Sandbox::new();
        let repo = s.repo("repo", &FILES);
        let (repo, finish_sync) = if linked {
            s.git(&repo, &["worktree", "add", "--detach", "../worktree"]);
            let worktree = s.path("worktree");
            assert!(worktree.join(".git").is_file());
            (worktree, "rm \"$cookie\" || exit 1")
        } else {
            let gitdir = s.path("gitdir");
            std::fs::rename(repo.join(".git"), &gitdir).unwrap();
            std::os::unix::fs::symlink(gitdir, repo.join(".git")).unwrap();
            (repo, "")
        };
        // Simulate a completed sync in the worktree and a sync still in
        // progress in the symlink checkout. Force a distinct stamp on
        // filesystems with coarse timestamps.
        let cookie = ".watchman-cookie-host-1-0";
        let body = format!(
            "if [ \"$3\" = status ]; then\n\
               if [ -e '{seen}' ]; then\n\
                 cookie=\"$2/{cookie}\"\n\
                 touch \"$cookie\" || exit 1\n\
                 {finish_sync}\n\
                 touch -t 200001010000 \"$2\" || exit 1\n\
               fi\n\
               touch '{seen}' || exit 1\n\
             fi\n",
            seen = s.path("seen").display()
        );
        let path = wrapped_git(&s, &body);
        let flags: &[&str] = if linked { &[] } else { &[REQUIRE] };
        let (code, stderr) = build(&s, &repo, "idx", flags, Some(&path));
        assert_eq!(code, Some(0), "{stderr}");
        let head = s.head(&repo);
        assert_eq!(
            note(&stderr),
            format!("note: the index holds commit {head}")
        );
        assert_eq!(commit_of(&s.path("idx")), Some(head));
        assert_eq!(repo.join(cookie).is_file(), !linked);
    }

    // An untracked file and an empty folder made after the walk.
    let s = Sandbox::new();
    let repo = s.repo("added", &FILES);
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && printf 'x\\n' > \"$2/new.c\" && mkdir \"$2/dir/new\"\n\
           touch '{seen}'\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    let head = s.head(&repo);
    assert_eq!(
        note(&stderr),
        format!("note: the index holds commit {head}")
    );
    assert_eq!(commit_of(&s.path("idx")), Some(head));
}

/// A file away for the walk, back for the second git status and away again
/// before the commit is recorded is missing from the index: no commit.
#[test]
fn a_file_back_only_for_git_status_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && mv '{away}' \"$2/dir/b.c\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/dir/b.c\" '{away}'; exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        away = s.path("away.c").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    let want =
        "note: the index records no served commit (dir/b.c of HEAD is missing from the index)";
    assert_eq!(note(&stderr), want);
    unrecorded(&s.path("idx"), &stderr, "");
}

/// A file away for the walk and back for the second git status, with an
/// untracked ignore file that names it made at that moment, is missing
/// from the index: no commit. HEAD's rules, not that file, decide.
#[test]
fn an_ignore_file_created_during_the_build_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           if [ -e '{seen}' ]; then\n\
             mv '{away}' \"$2/dir/b.c\" && printf 'b.c\\n' > \"$2/dir/.ignore\" || exit 1\n\
             exec \"$real\" \"$@\"\n\
           fi\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; mv \"$2/dir/b.c\" '{away}'; exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        away = s.path("away.c").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    let want =
        "note: the index records no served commit (dir/b.c of HEAD is missing from the index)";
    assert_eq!(note(&stderr), want);
    unrecorded(&s.path("idx"), &stderr, "");
}

/// Files that HEAD's own rules ignore, tracked by force, are not in the
/// index and do not stop the commit from being recorded.
#[test]
fn files_ignored_by_heads_rules_record_the_commit() {
    let s = Sandbox::new();
    let repo = s.repo(
        "repo",
        &[&FILES[..], &[(".gitignore", "*.log\nbuild/\n")]].concat(),
    );
    s.write(
        &repo,
        &[("a.log", "printk log\n"), ("build/x.c", "printk x\n")],
    );
    s.git(&repo, &["add", "-f", "a.log", "build/x.c"]);
    let head = s.commit(&repo, "forced");
    let (code, stderr) = build(&s, &repo, "idx", &[REQUIRE], None);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        note(&stderr),
        format!("note: the index holds commit {head}")
    );
    let index = s.path("idx").display().to_string();
    let out = s
        .fmgrep(&repo)
        .args(["--index", &index, "-l", "printk"])
        .output()
        .unwrap();
    let mut found: Vec<_> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    found.sort();
    assert_eq!(found, ["a.c", "dir/b.c", "dir/c.h"]);
}

/// A tracked `.jj` makes its folder the top of a repository to the walk,
/// so the root `.gitignore` no longer reaches into it, even inside a
/// whitelisted `.jj` directory.
#[test]
fn a_tracked_jj_folder_ends_the_reach_of_the_root_gitignore() {
    let s = Sandbox::new();
    let extra = [
        (".gitignore", "*.log\n"),
        (".ignore", "!/.jj/\n"),
        (".jj/inner/.jj", "jj\n"),
        (".jj/inner/x.log", "printk inner\n"),
        ("sub/.jj", "jj\n"),
        ("sub/x.log", "printk x\n"),
        ("y.log", "printk y\n"),
    ];
    let repo = s.repo("repo", &[&FILES[..], &extra].concat());
    s.git(
        &repo,
        &["add", "-f", ".jj/inner/x.log", "sub/x.log", "y.log"],
    );
    let head = s.commit(&repo, "jj");
    let (code, stderr) = build(&s, &repo, "idx", &[REQUIRE], None);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        note(&stderr),
        format!("note: the index holds commit {head}")
    );
    let index = s.path("idx").display().to_string();
    let out = s
        .fmgrep(&repo)
        .args(["--index", &index, "-l", "printk"])
        .output()
        .unwrap();
    let mut found: Vec<_> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    found.sort();
    assert_eq!(
        found,
        [".jj/inner/x.log", "a.c", "dir/b.c", "dir/c.h", "sub/x.log"]
    );
}

/// What the scratch folder of HEAD's ignore files cannot hold (a symlink, a
/// file that a filter changes on checkout) refuses only where the walk enters
/// the folder: in a hidden or an ignored folder, the commit is recorded, as
/// it was before the scratch folder existed.
#[cfg(unix)]
#[test]
fn what_the_scratch_folder_cannot_hold_refuses_only_in_a_folder_the_walk_enters() {
    let files = [&FILES[..], &[(".gitignore", "out/\n"), ("target", "x\n")]].concat();
    // (folder, name of the link, what it points to)
    let links = [
        (".cfg", ".gitignore", "../.gitignore"),
        ("out", ".gitignore", "../.gitignore"),
        ("out", ".jj", "target"),
        ("dir", ".gitignore", "../.gitignore"),
    ];
    for (folder, name, to) in links {
        let s = Sandbox::new();
        let repo = s.repo("repo", &files);
        std::fs::create_dir_all(repo.join(folder)).unwrap();
        std::os::unix::fs::symlink(to, repo.join(folder).join(name)).unwrap();
        let rel = format!("{folder}/{name}");
        s.git(&repo, &["add", "-f", &rel]);
        s.commit(&repo, "link");
        let (index, stderr) = s.index(&repo, "idx");
        if folder == "dir" {
            let want = format!("the ignore file {rel} is a symlink in HEAD");
            assert_eq!(reason(&stderr), want, "{rel}");
            unrecorded(&index, &stderr, &rel);
        } else {
            let want = format!("note: the index holds commit {}", s.head(&repo));
            assert_eq!(note(&stderr), want, "{rel}");
            assert_eq!(commit_of(&index), Some(s.head(&repo)), "{rel}");
        }
    }
}

/// An ignore file that a filter changes on checkout, in an ignored folder,
/// is not an input of the walk.
#[test]
fn a_converted_ignore_file_in_an_ignored_folder_records_the_commit() {
    let s = Sandbox::new();
    let extra = [
        (".gitignore", "out/\n"),
        (".gitattributes", "out/.gitignore filter=up\n"),
    ];
    let repo = s.repo("repo", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.up.smudge", "tr x h"]);
    s.git(&repo, &["config", "filter.up.clean", "tr h x"]);
    s.write(&repo, &[("out/.gitignore", "*.x\n")]);
    s.git(&repo, &["add", "-f", "out/.gitignore"]);
    s.commit(&repo, "out");
    std::fs::remove_file(repo.join("out/.gitignore")).unwrap();
    s.git(&repo, &["checkout", "--", "out/.gitignore"]);
    assert_eq!(
        std::fs::read_to_string(repo.join("out/.gitignore")).unwrap(),
        "*.h\n"
    );
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let (index, stderr) = s.index(&repo, "idx");
    assert_eq!(commit_of(&index), Some(s.head(&repo)), "{stderr}");
}

/// The scratch folder is made in the index's folder, not in `TMPDIR`: a
/// missing one does not stop the commit from being recorded.
#[test]
fn an_unusable_tmpdir_still_records_the_commit() {
    let s = Sandbox::new();
    let repo = s.repo(
        "repo",
        &[&FILES[..], &[("dir/.gitignore", "*.x\n")]].concat(),
    );
    let output = s.path("idx").display().to_string();
    let out = s
        .fmgrep(&repo)
        .env("TMPDIR", s.path("no/such/tmp"))
        .args(["index", "--store-docs", ".", "--output", &output])
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    assert_eq!(commit_of(&s.path("idx")), Some(s.head(&repo)), "{stderr}");
}

/// A `.jj` symlink in a folder the walk enters cannot prove where the
/// `.gitignore` above it stops.
#[test]
fn a_jj_symlink_cannot_prove_where_the_gitignore_stops() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &[&FILES[..], &[(".gitignore", "*.log\n")]].concat());
    s.write(&repo, &[("dir/x.log", "printk x\n")]);
    std::os::unix::fs::symlink("target", repo.join("dir/.jj")).unwrap();
    s.git(&repo, &["add", "-f", "dir/.jj", "dir/x.log"]);
    s.commit(&repo, "link");

    // The local untracked target makes the root .gitignore stop applying to
    // dir, so dir/x.log is indexed even though a clean checkout skips it.
    std::fs::create_dir(repo.join("dir/target")).unwrap();
    let (index, stderr) = s.index(&repo, "idx");
    assert_eq!(
        reason(&stderr),
        "the repository marker dir/.jj is a symlink in HEAD"
    );
    unrecorded(&index, &stderr, "");
}

/// Git's replace refs are not followed: a checkout reset to a replaced
/// HEAD holds the replacement's files, which another checkout of HEAD
/// does not have.
#[test]
fn a_replaced_head_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let head = s.head(&repo);
    s.write(&repo, &[("a.c", "printk replaced\n")]);
    let other = s.commit(&repo, "other");
    s.git(&repo, &["replace", &head, &other]);
    s.git(&repo, &["reset", "-q", "--hard", &head]);
    assert_eq!(s.head(&repo), head);
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let text = std::fs::read_to_string(repo.join("a.c")).unwrap();
    assert_eq!(text, "printk replaced\n");
    let (index, stderr) = s.index(&repo, "idx");
    let want = "note: the index records no served commit (a.c differs from HEAD)";
    assert_eq!(note(&stderr), want);
    unrecorded(&index, &stderr, "");
}

/// A file that git turns binary on checkout is left out of the index,
/// though its blob is text that a checkout without the filter searches.
#[test]
fn a_file_made_binary_on_checkout_records_no_commit() {
    let s = Sandbox::new();
    let extra = [
        ("nul.c", "printk Z\n"),
        (".gitattributes", "nul.c filter=nul\n"),
    ];
    let repo = s.repo("repo", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.nul.smudge", "tr Z '\\000'"]);
    s.git(&repo, &["config", "filter.nul.clean", "tr '\\000' Z"]);
    std::fs::remove_file(repo.join("nul.c")).unwrap();
    s.git(&repo, &["checkout", "--", "nul.c"]);
    assert_eq!(std::fs::read(repo.join("nul.c")).unwrap(), b"printk \0\n");
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let (index, stderr) = s.index(&repo, "idx");
    assert!(stderr.contains("skipped 1 non-text file(s)"), "{stderr}");
    let want = "note: the index records no served commit (nul.c differs from its blob in HEAD)";
    assert_eq!(note(&stderr), want);
    unrecorded(&index, &stderr, "");
}

/// A blob that git cannot read gives git's own reason.
#[test]
fn an_unreadable_blob_says_why_git_failed() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let oid = s.git(&repo, &["rev-parse", "HEAD:a.c"]);
    let object = repo
        .join(".git/objects")
        .join(&oid[..2])
        .join(oid[2..].trim());
    let mut mode = std::fs::metadata(&object).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o644);
    std::fs::set_permissions(&object, mode).unwrap();
    std::fs::write(&object, "not an object").unwrap();
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let (index, stderr) = s.index(&repo, "idx");
    let note = note(&stderr);
    assert!(
        note.starts_with("note: the index records no served commit (git failed: "),
        "{note}"
    );
    assert!(!note.contains("has no blob"), "{note}");
    unrecorded(&index, &stderr, "");
}

/// A tracked ignore file that a filter changes on checkout holds rules
/// that a checkout of HEAD without the filter does not have, while git
/// status shows no change: here it leaves `dir/c.h` out.
#[test]
fn an_ignore_file_converted_on_checkout_records_no_commit() {
    let s = Sandbox::new();
    let extra = [
        ("dir/.ignore", "*.x\n"),
        (".gitattributes", ".ignore filter=up\n"),
    ];
    let repo = s.repo("repo", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.up.smudge", "tr x h"]);
    s.git(&repo, &["config", "filter.up.clean", "tr h x"]);
    std::fs::remove_file(repo.join("dir/.ignore")).unwrap();
    s.git(&repo, &["checkout", "--", "dir/.ignore"]);
    let text = std::fs::read_to_string(repo.join("dir/.ignore")).unwrap();
    assert_eq!(text, "*.h\n");
    assert_eq!(s.git(&repo, &["status", "--porcelain"]), "");
    let (index, stderr) = s.index(&repo, "idx");
    let why = "the ignore file dir/.ignore differs from its blob in HEAD";
    assert_eq!(
        note(&stderr),
        format!("note: the index records no served commit ({why})")
    );
    unrecorded(&index, &stderr, "");
}

/// A converted ignore file that is absent while the walk runs cannot prove
/// HEAD: its blob would hide files that the checkout's rules keep.
#[test]
fn a_converted_ignore_file_missing_from_the_walk_cannot_prove_head() {
    let s = Sandbox::new();
    let extra = [
        ("dir/.ignore", "b.c\n"),
        (".gitattributes", ".ignore filter=up\n"),
    ];
    let repo = s.repo("repo", &[&FILES[..], &extra].concat());
    s.git(&repo, &["config", "filter.up.clean", "tr A-Z a-z"]);
    s.git(&repo, &["config", "filter.up.smudge", "tr a-z A-Z"]);
    std::fs::remove_file(repo.join("dir/.ignore")).unwrap();
    s.git(&repo, &["checkout", "--", "dir/.ignore"]);
    assert_eq!(
        std::fs::read_to_string(repo.join("dir/.ignore")).unwrap(),
        "B.C\n"
    );

    // Both files are absent while the walk runs. The blob would ignore b.c,
    // though the checkout's actual rules keep it.
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           if [ -e '{seen}' ]; then\n\
             mv '{away}/ignore' \"$2/dir/.ignore\" && mv '{away}/b.c' \"$2/dir/b.c\" || exit 1\n\
             exec \"$real\" \"$@\"\n\
           fi\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'\n\
           mv \"$2/dir/.ignore\" '{away}/ignore' && mv \"$2/dir/b.c\" '{away}/b.c' || exit 1\n\
           exit $code\n\
         fi\n",
        seen = s.path("seen").display(),
        away = s.path("").display(),
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    assert_eq!(
        reason(&stderr),
        "the ignore file dir/.ignore differs from its blob in HEAD"
    );
    unrecorded(&s.path("idx"), &stderr, "");
}

/// An ignore file edited for the walk and restored for git status gave the
/// walk other rules than HEAD's.
#[test]
fn an_ignore_file_edited_during_the_build_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &[&FILES[..], &[("dir/.ignore", "*.x\n")]].concat());
    let body = format!(
        "if [ \"$3\" = status ]; then\n\
           [ -e '{seen}' ] && printf '*.x\\n' > \"$2/dir/.ignore\" && exec \"$real\" \"$@\"\n\
           \"$real\" \"$@\"; code=$?; touch '{seen}'; printf '*.h\\n' > \"$2/dir/.ignore\"; exit $code\n\
         fi\n",
        seen = s.path("seen").display()
    );
    let stderr = index_with(&s, &repo, &wrapped_git(&s, &body));
    let why = "the ignore file dir/.ignore changed during the build";
    assert_eq!(
        note(&stderr),
        format!("note: the index records no served commit ({why})")
    );
    unrecorded(&s.path("idx"), &stderr, "");
}

/// Leading blanks belong to a gitignore pattern: ` #v.c` is a rule for the
/// file ` #v.c`, not a comment.
#[test]
fn a_pattern_after_blanks_outside_records_no_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &[&FILES[..], &[(" #v.c", "printk v\n")]].concat());
    s.write(&s.path("config"), &[("git/ignore", " #v.c\n")]);
    let (index, stderr) = s.index(&repo, "idx");
    let why = format!(
        "the ignore file {} outside the checkout hides  #v.c",
        s.path("config/git/ignore").display()
    );
    assert_eq!(
        note(&stderr),
        format!("note: the index records no served commit ({why})")
    );
    unrecorded(&index, &stderr, "");
}

/// A server's `status` reports the format and the served commit of a
/// `--store-docs` index, and no commit for an index that reads the tree;
/// `fmgrep status --server` prints both, one line each.
#[test]
fn status_reports_the_served_commit() {
    let s = Sandbox::new();
    let repo = s.repo("repo", &FILES);
    let (index, _) = s.index(&repo, "idx");
    let (_server, addr) = s.serve(&index, &[]);
    let status = s.status(&addr);
    assert_eq!(status["format"], 10);
    assert_eq!(status["commit"]["vcs"], "git");
    assert_eq!(status["commit"]["id"], s.head(&repo));
    let lines = s.status_lines(&addr);
    let commit = format!("commit: git {}", s.head(&repo));
    assert_eq!(lines[1], "format: 10", "{lines:?}");
    // Then the reason, which an index of a commit does not have.
    let n = lines.len();
    assert_eq!(
        lines[n - 2..],
        [commit.as_str(), "why_no_commit: none"],
        "{lines:?}"
    );
    assert!(status.get("why_no_commit").is_none(), "{status}");
    let plain = s.path("plain").display().to_string();
    let out = s.run(&repo, &["index", ".", "--output", &plain]);
    assert!(out.status.success());
    let (_server, addr) = s.serve(&s.path("plain"), &["--no-watch"]);
    assert!(s.status(&addr).get("commit").is_none());
    let lines = s.status_lines(&addr);
    let n = lines.len();
    assert_eq!(
        lines[n - 2..],
        ["commit: none", "why_no_commit: none"],
        "{lines:?}"
    );
}
