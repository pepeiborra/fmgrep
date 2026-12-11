//! A search through a server from a checkout, with a private watchman
//! daemon: git once, for the baseline, then watchman; and without one,
//! git on every search, with a warning that comes once.

use std::path::{Path, PathBuf};
use std::process::Output;

use fmgrep_index::source::cache::Cache;

use crate::remote::{ASKED_GIT, Remote, stderr, stdout};

const FILES: [(&str, &str); 4] = [
    ("a.c", "printk a\n"),
    ("dir/b.c", "printk b\n"),
    ("dir/sub/c.h", "printk c\n"),
    ("e.c", "printk e\n"),
];

/// A `git` first on `PATH` that logs each run to `log`, then runs the real
/// one; and the `PATH` that puts it first.
fn logging_git(r: &Remote) -> (PathBuf, String) {
    let log = r.s.path("git.log");
    let path = first_on_path(r, "bin", |real| {
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        )
    });
    (log, path)
}

/// A `git` in the directory `dir` of the sandbox, the shell script that
/// `script` writes around the real one; and the `PATH` that puts it
/// first.
fn first_on_path(r: &Remote, dir: &str, script: impl Fn(&Path) -> String) -> String {
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let bin = r.s.path(dir);
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("git"), script(&real)).unwrap();
    let mut mode = std::fs::metadata(bin.join("git")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(bin.join("git"), mode).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    path.into_string().unwrap()
}

/// `args` through the server from the client's top, `git` logged: the
/// output and the git runs of the last try, by [`Remote::tried`].
fn logged(r: &Remote, log: &Path, path: &str, args: &[&str]) -> (Output, Vec<String>) {
    logged_env(r, log, path, &[], args)
}

/// [`logged`], with the variables `env` set.
fn logged_env(
    r: &Remote,
    log: &Path,
    path: &str,
    env: &[(&str, &str)],
    args: &[&str],
) -> (Output, Vec<String>) {
    let out = r.tried(|| {
        let _ = std::fs::remove_file(log);
        let mut cmd = r.s.fmgrep(&r.client);
        if let Some(daemon) = &r.daemon {
            cmd.env("WATCHMAN_SOCK", &daemon.sock);
        }
        cmd.env("FMGREP_SERVER", &r.addr)
            .env("PATH", path)
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    });
    let runs = std::fs::read_to_string(log).unwrap_or_default();
    (out, runs.lines().map(str::to_owned).collect())
}

/// `--ignore-local-changes` runs no git, and asks nothing of watchman:
/// the server's answer alone, with an edit that a merged answer would
/// show, and no line about git or watchman.
#[test]
fn ignore_local_changes_runs_no_git() {
    let r = Remote::new(&FILES);
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[("a.c", "none\n")]);
    let args = ["--ignore-local-changes", "-l", "printk"];
    for _ in 0..2 {
        let (out, runs) = logged(&r, &log, &path, &args);
        assert_eq!(
            (stdout(&out), stderr(&out), runs),
            (
                "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n".to_owned(),
                String::new(),
                Vec::<String>::new()
            )
        );
    }
}

/// With watchman, the first search asks git, the later ones do not, and
/// every one answers as a local index of the checkout: an edit, a
/// directory moved in from outside, one renamed, one deleted.
#[test]
fn later_searches_ask_watchman_not_git() {
    let r = Remote::new(&FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (log, path) = logging_git(&r);
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    assert!(runs.iter().any(|r| r.contains("status")), "{runs:?}");
    asked_again(&r, &out, "no record of an earlier search");
    let c = &r.client;
    let changes: [fn(&Remote, &Path); 7] = [
        |r, c| {
            r.s.write(c, &[("a.c", "none\n"), ("dir/n.c", "printk n\n")])
        },
        |r, c| {
            r.s.write(&r.s.path("outside"), &[("m/x.c", "printk moved\n")]);
            std::fs::rename(r.s.path("outside/m"), c.join("dir/m")).unwrap();
        },
        |_, c| std::fs::rename(c.join("dir/sub"), c.join("dir/renamed")).unwrap(),
        |_, c| std::fs::remove_dir_all(c.join("dir/renamed")).unwrap(),
        // The files of `dir` are seen through a symlink now: gone.
        |_, c| {
            std::fs::rename(c.join("dir"), c.join("dir.real")).unwrap();
            std::os::unix::fs::symlink("dir.real", c.join("dir")).unwrap();
        },
        |r, c| {
            std::fs::remove_file(c.join("e.c")).unwrap();
            r.s.write(c, &[("e.c/inner.c", "printk inner\n")]);
        },
        |_, _| {},
    ];
    for change in changes {
        change(&r, c);
        daemon.watch(c);
        let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
        assert_eq!(stderr(&out), "");
        assert_eq!(runs, Vec::<String>::new(), "no git");
        let want = r.oracle("", &["-l", "printk"]);
        assert_eq!(stdout(&out), stdout(&want));
    }
    // A commit moves HEAD, a ref and the index, and the entries stay: git
    // lists them once to see so, and is not asked what differs.
    r.s.commit(c, "on top");
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    // The commit tracked the new files, so git also says whether it
    // converts them.
    checked_and_converts(&out, &bare(runs));
    assert_eq!(stdout(&out), stdout(&r.oracle("", &["-l", "printk"])));
}

/// The run that a library makes, with no `-C`, to find the installation's
/// config file.
const LIBRARY_CONFIG: &str = "config -lz --show-origin --no-includes --show-scope --name-only";

/// The git runs of `runs` without the `-C <checkout>` that starts each,
/// less the library's own run to find the installation's config file. Any
/// other run without a `-C` stays, so that a stray one is seen.
fn bare(runs: Vec<String>) -> Vec<String> {
    let rest = |run: String| match run.strip_prefix("-C ").and_then(|r| r.split_once(' ')) {
        Some((_, rest)) => rest.to_owned(),
        None => run,
    };
    runs.into_iter()
        .filter(|run| run != LIBRARY_CONFIG)
        .map(rest)
        .collect()
}

/// A git run without `-C` is not hidden, except the library's own.
#[test]
fn bare_keeps_a_stray_run() {
    let runs = vec![
        LIBRARY_CONFIG.to_owned(),
        "-C /w ls-files -z -s -v".to_owned(),
        "status --porcelain=v2".to_owned(),
    ];
    assert_eq!(bare(runs), ["ls-files -z -s -v", "status --porcelain=v2"]);
}

/// A search from a checkout with a daemon: the baseline, with its one
/// warning that git was asked; then `setup` (before it) and `change`
/// (after it), and the search again, with the logging git. The answer is
/// the oracle's, and the output and the git runs are returned.
fn after(
    files: &[(&str, &str)],
    setup: impl FnOnce(&Remote, &Path),
    change: impl FnOnce(&Remote, &Path),
) -> Option<(Output, Vec<String>)> {
    let r = Remote::new(files);
    let daemon = r.daemon.as_ref()?;
    let c = &r.client;
    setup(&r, c);
    let (log, path) = logging_git(&r);
    let (first, _) = logged(&r, &log, &path, &["-l", "printk"]);
    asked_again(&r, &first, "no record of an earlier search");
    change(&r, c);
    daemon.watch(c);
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), stdout(&r.oracle("", &["-l", "printk"])));
    Some((out, bare(runs)))
}

/// What the search ran when the index moved but its entries did not: no
/// git, no ask.
fn checked_only(out: &Output, runs: &[String]) {
    assert_eq!(stderr(out), "");
    assert!(runs.is_empty(), "{runs:?}");
}

/// What it ran when the entries changed with nothing that git refuses:
/// what finds whether git would convert a file; no `status`.
fn checked_and_converts(out: &Output, runs: &[String]) {
    assert_eq!(stderr(out), "");
    let asked = |r: &String| r.starts_with("status") || r.starts_with("diff-tree");
    assert!(!runs.iter().any(asked), "{runs:?}");
}

/// A search that finds nothing new, and `fmgrep status`, write nothing to
/// the cache: the file keeps its inode and mtime, and no file comes or
/// goes. A change in the checkout is written.
#[test]
fn a_clean_search_writes_nothing_to_the_cache() {
    use std::os::unix::fs::MetadataExt as _;
    let r = Remote::new(&FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (log, path) = logging_git(&r);
    let (first, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    asked_again(&r, &first, "no record of an earlier search");
    assert!(bare(runs).iter().any(|r| r.starts_with("status")));
    let seen = || {
        let m = std::fs::metadata(r.cache_file()).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(r.s.path("cache/fmgrep"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        (m.ino(), m.mtime(), m.mtime_nsec(), m.len(), names)
    };
    let before = seen();
    std::thread::sleep(std::time::Duration::from_millis(50));
    for args in [["-l", "printk"], ["-c", "printk"]] {
        let (out, runs) = logged(&r, &log, &path, &args);
        checked_only(&out, &bare(runs));
        assert_eq!(seen(), before, "{args:?}");
    }
    let status = r.s.run(&r.client, &["status", "--server", &r.addr]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(seen(), before, "status");
    r.s.write(&r.client, &[("a.c", "none\n"), ("new.c", "printk new\n")]);
    daemon.watch(&r.client);
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), stdout(&r.oracle("", &["-l", "printk"])));
    assert!(bare(runs).is_empty());
    assert_ne!(seen().0, before.0, "an edit is written");
}

/// A stat-only rewrite of the index (`git status` after a touch) is no
/// reason to ask git what differs.
#[test]
fn a_status_after_a_touch_does_not_ask_git() {
    let touch = |r: &Remote, c: &Path| {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(c.join("a.c"))
            .unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        file.set_modified(later).unwrap();
        r.s.git(c, &["status", "--short"]);
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, touch) {
        checked_only(&out, &runs);
    }
}

/// Staging a changed file, a commit, and a `reset --soft` after it: the
/// entries stay, and the last two move HEAD and a ref only.
#[test]
fn add_commit_and_reset_soft_do_not_ask_git() {
    let edit = |r: &Remote, c: &Path| r.s.write(c, &[("a.c", "none\n")]);
    let add = |r: &Remote, c: &Path| {
        edit(r, c);
        r.s.git(c, &["add", "a.c"]);
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, add) {
        checked_only(&out, &runs);
    }
    let commit = |r: &Remote, c: &Path| {
        edit(r, c);
        r.s.commit(c, "on top");
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, commit) {
        checked_only(&out, &runs);
    }
    // HEAD is already past the served commit in the record: the soft
    // reset moves a ref alone, and no git runs.
    let soft = |r: &Remote, c: &Path| {
        r.s.git(c, &["reset", "-q", "--soft", "HEAD~1"]);
    };
    let on_top = |r: &Remote, c: &Path| {
        edit(r, c);
        r.s.commit(c, "on top");
    };
    if let Some((out, runs)) = after(&FILES, on_top, soft) {
        assert_eq!((stderr(&out), runs), (String::new(), Vec::new()));
    }
}

/// A change of the checkout.
type Change = fn(&Remote, &Path);

/// A search through a server of another commit than the checkout's, in the
/// cache file that holds its records: the first search, and the git runs of
/// the later ones.
fn through(r: &Remote, log: &Path, path: &str, addr: &str) -> (Output, Vec<String>) {
    let (out, runs) = logged_env(r, log, path, &[("FMGREP_SERVER", addr)], &["-l", "printk"]);
    (out, bare(runs))
}

/// A server of the commit that the origin holds at `rev`, indexed as `name`.
fn server_of(r: &Remote, rev: &str, name: &str) -> (crate::Server, String) {
    r.s.git(&r.origin, &["checkout", "-q", rev]);
    let (index, _) = r.s.index(&r.origin, name);
    let served = r.s.serve(&index, &[]);
    r.s.git(&r.origin, &["checkout", "-q", "main"]);
    served
}

/// Servers of two commits of one checkout, each searched in turn: each keeps
/// its record, so the staging of a file, a commit and a branch that is left
/// and come back to ask git of neither; an edit of `.git/info/exclude` or of
/// the config, which each record was stamped against, is seen by both.
#[test]
fn two_servers_of_two_commits_keep_a_record_each() {
    let r = Remote::after(&[("a.c", "printk old\n")], &FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (_other, addr1) = server_of(&r, "HEAD~1", "idx1");
    let (log, path) = logging_git(&r);
    let servers = [r.addr.clone(), addr1];
    let search = |at: usize| through(&r, &log, &path, &servers[at]);
    for at in 0..2 {
        let (out, _) = search(at);
        assert!(
            stderr(&out).starts_with(crate::remote::ASKED_AGAIN),
            "{}",
            stderr(&out)
        );
    }
    // Nothing changed: searches through either server write nothing.
    let stat = || {
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::metadata(r.cache_file()).unwrap();
        (m.ino(), m.mtime(), m.mtime_nsec())
    };
    let written = stat();
    std::thread::sleep(std::time::Duration::from_millis(50));
    for at in [0, 1, 0, 1] {
        let (out, runs) = search(at);
        checked_only(&out, &runs);
        assert_eq!(stat(), written, "server {at}");
    }
    let c = &r.client;
    let args = ["-l", "printk"];
    let steps: [(&str, Change); 4] = [
        ("add", |r, c| {
            r.s.write(c, &[("a.c", "none\n")]);
            r.s.git(c, &["add", "a.c"]);
        }),
        ("commit", |r, c| {
            r.s.write(c, &[("a.c", "printk again\n")]);
            r.s.commit(c, "on top");
        }),
        ("a branch", |r, c| {
            r.s.git(c, &["checkout", "-q", "-b", "side"]);
        }),
        ("back to main", |r, c| {
            r.s.git(c, &["checkout", "-q", "-"]);
        }),
    ];
    for (what, change) in steps {
        change(&r, c);
        daemon.watch(c);
        let want = stdout(&r.oracle("", &args));
        for at in 0..2 {
            let (out, runs) = search(at);
            assert_eq!(stderr(&out), "", "{what}, server {at}");
            let asked = |r: &String| r.starts_with("status") || r.starts_with("diff-tree");
            assert!(!runs.iter().any(asked), "{what}, server {at}: {runs:?}");
            assert_eq!(stdout(&out), want, "{what}, server {at}");
        }
    }
    // What each record was stamped against changed: both ask, naming it.
    let edits: [(&str, Change); 2] = [
        (".git/info/exclude", |r, c| {
            r.s.write(c, &[(".git/info/exclude", "# edited\n")])
        }),
        (".git/config", |r, c| {
            r.s.git(c, &["config", "core.x", "y"]);
        }),
    ];
    for (file, change) in edits {
        change(&r, c);
        daemon.watch(c);
        for at in 0..2 {
            let (out, _) = search(at);
            let said = stderr(&out);
            assert!(
                said.starts_with(crate::remote::ASKED_AGAIN),
                "{file}, server {at}: {said}"
            );
            assert!(
                said.contains(&format!("{file} changed")),
                "{file}, server {at}: {said}"
            );
        }
    }
}

/// Three servers, three commits: after the first round, none of the searches
/// of the next rounds asks git.
#[test]
fn three_servers_of_three_commits_ask_git_once_each() {
    let r = Remote::after(&[("a.c", "printk old\n")], &FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (_one, addr1) = server_of(&r, "HEAD~1", "idx1");
    r.s.write(&r.origin, &[("n.c", "printk n\n")]);
    r.s.commit(&r.origin, "third");
    let (_two, addr2) = server_of(&r, "main", "idx2");
    r.s.git(&r.client, &["fetch", "-q", "origin"]);
    daemon.watch(&r.client);
    let (log, path) = logging_git(&r);
    let servers = [r.addr.clone(), addr1, addr2];
    for round in 0..4 {
        if round > 0 {
            r.s.write(&r.client, &[("a.c", &format!("printk round {round}\n"))]);
            r.s.commit(&r.client, "round");
            daemon.watch(&r.client);
        }
        let want = stdout(&r.oracle("", &["-l", "printk"]));
        for (at, addr) in servers.iter().enumerate() {
            let (out, runs) = through(&r, &log, &path, addr);
            let asked = |r: &String| r.starts_with("status") || r.starts_with("diff-tree");
            match round {
                0 => assert!(
                    stderr(&out).starts_with(crate::remote::ASKED_AGAIN),
                    "{}",
                    stderr(&out)
                ),
                _ => {
                    assert_eq!(stderr(&out), "", "round {round}, server {at}");
                    assert!(
                        !runs.iter().any(asked),
                        "round {round}, server {at}: {runs:?}"
                    );
                }
            }
            assert_eq!(stdout(&out), want, "round {round}, server {at}");
        }
    }
}

/// A file that git ignores comes to be tracked (`add -f`), and another
/// stops being (`rm --cached`), and is edited after: the entries
/// differ, git is not asked, and every answer is the oracle's.
#[test]
fn tracking_and_untracking_a_file_does_not_ask_git() {
    let ignored = |r: &Remote, c: &Path| {
        r.s.write(
            c,
            &[
                (".git/info/exclude", "ign.txt\n"),
                ("ign.txt", "printk i\n"),
            ],
        );
    };
    let force = |r: &Remote, c: &Path| {
        r.s.git(c, &["add", "-f", "ign.txt"]);
    };
    if let Some((out, runs)) = after(&FILES, ignored, force) {
        checked_and_converts(&out, &runs);
    }
    let untrack = |r: &Remote, c: &Path| {
        r.s.git(c, &["rm", "-q", "--cached", "e.c"]);
        r.s.write(c, &[("e.c", "none\n")]);
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, untrack) {
        checked_and_converts(&out, &runs);
    }
}

/// Another branch, and a rebase: git writes the files that differ and
/// watchman says so; the entries differ, and git is not asked.
#[test]
fn a_checkout_and_a_rebase_do_not_ask_git() {
    let side = |r: &Remote, c: &Path| {
        r.s.git(c, &["checkout", "-q", "-b", "side"]);
        r.s.write(c, &[("a.c", "none\n"), ("n.c", "printk n\n")]);
        r.s.commit(c, "side");
        r.s.git(c, &["checkout", "-q", "-"]);
    };
    let switch = |r: &Remote, c: &Path| {
        r.s.git(c, &["checkout", "-q", "side"]);
    };
    if let Some((out, runs)) = after(&FILES, side, switch) {
        checked_and_converts(&out, &runs);
    }
    let rebase = |r: &Remote, c: &Path| {
        r.s.write(c, &[("e.c", "none\n")]);
        r.s.commit(c, "main");
        r.s.git(c, &["rebase", "-q", "HEAD", "side"]);
    };
    if let Some((out, runs)) = after(&FILES, side, rebase) {
        checked_and_converts(&out, &runs);
    }
}

/// A branch whose config file (`includeIf "onbranch:side"`) sets
/// `core.autocrlf`: a checkout of it changes no file, but git's settings,
/// and the search falls back with the warning, as a first search on that
/// branch does. Also in a reftable repository, where a checkout leaves the
/// HEAD file as it is (with a git that cannot migrate, ref files again).
#[test]
fn a_branch_that_turns_a_conversion_on_asks_git_again() {
    for reftable in [false, true] {
        a_switch_to_a_converting_branch(reftable);
    }
}

fn a_switch_to_a_converting_branch(reftable: bool) {
    let side = |r: &Remote, c: &Path| {
        let migrate = ["refs", "migrate", "--ref-format=reftable"];
        if reftable && r.s.git_output(c, &migrate).status.success() {
            assert!(c.join(".git/reftable/tables.list").exists());
        }
        std::fs::write(c.join(".git/side.cfg"), "[core]\n\tautocrlf = true\n").unwrap();
        r.s.git(c, &["config", "includeIf.onbranch:side.path", "side.cfg"]);
        r.s.git(c, &["branch", "side"]);
    };
    let switch = |r: &Remote, c: &Path| {
        r.s.git(c, &["checkout", "-q", "side"]);
    };
    if let Some((out, runs)) = after(&FILES, side, switch) {
        let converts =
            "warning: local changes are ignored (git converts files (core.autocrlf=true))";
        assert!(stderr(&out).starts_with(converts), "{}", stderr(&out));
        assert!(runs.iter().any(|r| r.starts_with("status")), "{runs:?}");
    }
}

/// What a new ask would refuse is still refused: a skip-worktree bit set
/// later, a submodule added, and a file that an attribute converts, now
/// tracked. Each asks git, which refuses.
#[test]
fn what_a_new_ask_refuses_is_still_refused() {
    let hide = |r: &Remote, c: &Path| {
        r.s.git(c, &["update-index", "--skip-worktree", "e.c"]);
    };
    let refused = |out: &Output, runs: &[String], why: &str| {
        let line = format!("warning: local changes are ignored ({why})");
        assert!(stderr(out).starts_with(&line), "{}", stderr(out));
        assert!(runs.iter().any(|r| r.starts_with("status")), "{runs:?}");
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, hide) {
        let why = "git hides changes to 1 file (assume-unchanged or skip-worktree)";
        refused(&out, &runs, why);
    }
    let submodule = |r: &Remote, c: &Path| {
        let cache = format!("160000,{},sub", r.commit);
        r.s.git(c, &["update-index", "--add", "--cacheinfo", &cache]);
    };
    if let Some((out, runs)) = after(&FILES, |_, _| {}, submodule) {
        refused(&out, &runs, "the checkout holds a submodule (sub)");
    }
    let mut files = FILES.to_vec();
    files.push((".gitattributes", "*.txt ident\n"));
    let untracked = |r: &Remote, c: &Path| r.s.write(c, &[("n.txt", "printk n\n")]);
    let r = Remote::new(&files);
    if let Some(daemon) = &r.daemon {
        let c = &r.client;
        untracked(&r, c);
        let (log, path) = logging_git(&r);
        logged(&r, &log, &path, &["-l", "printk"]);
        r.s.git(c, &["add", "n.txt"]);
        daemon.watch(c);
        let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
        let why = "git converts files (the attribute ident applies to n.txt)";
        refused(&out, &bare(runs), why);
    }
}

/// The one line of a search that asked git for a new baseline, `why`.
fn asked_again(r: &Remote, out: &Output, why: &str) {
    let text = stderr(out);
    let want = format!(
        "warning: asked git what differs from the served commit {} ({why}; took ",
        &r.commit[..7]
    );
    assert!(
        text.starts_with(&want) && text.ends_with("); later searches ask watchman\n"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 1, "{text}");
}

/// A restarted daemon, or another one, cannot say what changed since the
/// record's token: git is asked again, and the answer is right.
#[test]
fn a_restarted_or_another_daemon_asks_git_again() {
    let mut r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    logged(&r, &log, &path, &["-l", "printk"]);
    r.s.write(&r.client, &[("e.c", "none\n")]);
    let daemon = r.daemon.as_mut().unwrap();
    daemon.restart();
    daemon.watch(&r.client);
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert!(runs.iter().any(|r| r.contains("status")), "{runs:?}");
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\n");
    let why = "watchman restarted, added the watch again or pruned deleted files since the last \
               search";
    asked_again(&r, &out, why);
    let mut other = r.s.fmgrep(&r.client);
    let out = other
        .env("WATCHMAN_SOCK", r.s.path("no-daemon"))
        .env("FMGREP_SERVER", &r.addr)
        .args(["-l", "printk"])
        .output()
        .unwrap();
    assert!(stderr(&out).starts_with(ASKED_GIT), "{}", stderr(&out));
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\n");
}

/// `args` through the server from the client's top with no daemon to ask
/// (`WATCHMAN_SOCK` names `sock`, where none listens), `git` logged: the
/// output and the git runs.
fn unwatched(
    r: &Remote,
    log: &Path,
    path: &str,
    sock: &Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> (Output, Vec<String>) {
    let _ = std::fs::remove_file(log);
    let out = (r.s.fmgrep(&r.client))
        .env("WATCHMAN_SOCK", sock)
        .env("FMGREP_SERVER", &r.addr)
        .env("PATH", path)
        .envs(env.iter().copied())
        .args(args)
        .output()
        .unwrap();
    let runs = std::fs::read_to_string(log).unwrap_or_default();
    (out, runs.lines().map(str::to_owned).collect())
}

/// Without watchman each search asks git, and the line that says so comes
/// once for each reason and served commit: not with the second search,
/// again when the reason is another. `FMGREP_VERBOSE=1` says it every
/// time. Each search answers the same.
#[test]
fn without_watchman_every_search_asks_git_and_says_so_once() {
    let r = Remote::new(&FILES);
    let (log, path) = logging_git(&r);
    let (none, other) = (r.s.path("no-daemon"), r.s.path("other-daemon"));
    let search = |sock: &Path, env: &[(&str, &str)]| {
        let (out, runs) = unwatched(&r, &log, &path, sock, env, &["-l", "printk"]);
        assert!(runs.iter().any(|r| r.contains("status")), "{runs:?}");
        assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
        stderr(&out)
    };
    let verbose = [("FMGREP_VERBOSE", "1")];
    let lines = |text: &str| text.lines().filter(|l| l.starts_with(ASKED_GIT)).count();
    let says = |text: &str, sock: &Path| {
        let short = &r.commit[..7];
        let why = format!("no watchman daemon answers on {} (", sock.display());
        let want = format!("{ASKED_GIT}{why}");
        let took = format!("); asked git what differs from the served commit {short} (took ");
        let line = text.lines().find(|l| l.starts_with(ASKED_GIT));
        line.is_some_and(|l| l.starts_with(&want) && l.contains(&took)) && lines(text) == 1
    };
    let first = search(&none, &[]);
    assert!(says(&first, &none) && first.lines().count() == 1, "{first}");
    assert_eq!(search(&none, &[]), "", "the second search");
    assert_eq!(search(&none, &[]), "", "and the third");
    for _ in 0..2 {
        let text = search(&none, &verbose);
        assert!(says(&text, &none), "{text}");
    }
    assert_eq!(search(&none, &[]), "", "said, and verbose changed nothing");
    // Another reason: the daemon that cannot answer is another one.
    let text = search(&other, &[]);
    assert!(says(&text, &other) && text.lines().count() == 1, "{text}");
    assert_eq!(search(&other, &[]), "");
    let text = search(&none, &[]);
    assert!(says(&text, &none), "back to the first reason: {text}");
}

/// The git commands of `runs`, allowing gix's installation config lookup.
fn commands<'a>(r: &Remote, runs: &'a [String]) -> Vec<&'a str> {
    let prefix = format!("-C {} ", r.client.display());
    runs.iter()
        // gix tries `--show-scope` and, where git is older than 2.26 and
        // refuses it, asks again without.
        .filter(|run| !run.starts_with("config -lz --show-origin --no-includes "))
        .map(|run| run.strip_prefix(&prefix).unwrap_or(run))
        .map(|run| run.split_once(' ').map_or(run, |(command, _)| command))
        .collect()
}

/// One ask of git runs these commands and no more: the count only goes
/// down. Without watchman, and for the first search with it.
#[test]
fn one_ask_of_git_runs_few_processes() {
    let r = Remote::new(&FILES);
    let (log, path) = logging_git(&r);
    let sock = r.s.path("no-daemon");
    let (out, runs) = unwatched(&r, &log, &path, &sock, &[], &["-l", "printk"]);
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    let want = ["status"];
    assert_eq!(commands(&r, &runs), want, "without watchman: {runs:?}");
    if r.daemon.is_none() {
        return;
    }
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    let want = ["status"];
    assert_eq!(commands(&r, &runs), want, "with watchman: {runs:?}");
}

/// Attributes that convert nothing (`* -text`, `eol=lf`, a comment with
/// the word filter) and a filter that no file uses, set twice (once through
/// an include), start no attribute probe: the search asks git for `status`
/// only, and with watchman the later ones ask it nothing.
#[test]
fn benign_attributes_and_an_unused_filter_start_no_attribute_probe() {
    let attributes = "# the filter of a file is set below\n* -text\n*.txt eol=lf\n";
    let files = [
        (".gitattributes", attributes),
        ("a.c", "printk a\n"),
        ("b.txt", "printk b\n"),
    ];
    let r = Remote::new(&files);
    let (log, path) = logging_git(&r);
    let lfs = "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\
        \tprocess = git-lfs filter-process\n";
    let included = r.s.path("lfs.config");
    std::fs::write(&included, lfs).unwrap();
    let config = r.client.join(".git/config");
    let text = format!("{lfs}[include]\n\tpath = {}\n", included.display());
    std::fs::write(&config, std::fs::read_to_string(&config).unwrap() + &text).unwrap();
    // The served answer alone cannot include this match.
    r.s.write(&r.client, &[("local.c", "printk local\n")]);
    let want = "a.c\nb.txt\nlocal.c\n";
    let sock = r.s.path("no-daemon");
    let (out, runs) = unwatched(&r, &log, &path, &sock, &[], &["-l", "printk"]);
    assert_eq!(stdout(&out), want, "{}", stderr(&out));
    assert_eq!(
        commands(&r, &runs),
        ["status"],
        "without watchman: {runs:?}"
    );
    if r.daemon.is_none() {
        return;
    }
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), want, "{}", stderr(&out));
    assert_eq!(
        commands(&r, &runs),
        ["status"],
        "the first search: {runs:?}"
    );
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!(stdout(&out), want, "{}", stderr(&out));
    assert!(commands(&r, &runs).is_empty(), "the later search: {runs:?}");
}

/// A watchman that answers in between makes the line come again once it
/// cannot answer: the record, and the note of what was said, go with it.
#[test]
fn the_line_returns_once_watchman_has_answered_and_gone() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let none = r.s.path("no-daemon");
    let search = |sock: &Path| {
        let (out, _) = unwatched(&r, &log, &path, sock, &[], &["-l", "printk"]);
        assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
        stderr(&out)
    };
    assert!(search(&none).starts_with(ASKED_GIT));
    assert_eq!(search(&none), "");
    let (out, _) = logged(&r, &log, &path, &["-l", "printk"]);
    asked_again(&r, &out, "no record of an earlier search");
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert_eq!((stderr(&out), runs), (String::new(), Vec::new()));
    assert!(search(&none).starts_with(ASKED_GIT), "watchman went away");
    assert_eq!(search(&none), "");
}

/// The config files that git reads are stamped, also one that
/// `include.path` brings in, and the excludes file that it sets: a change
/// to one makes the next search ask git again.
#[test]
fn a_changed_config_file_asks_git_again() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let (included, excludes) = (r.s.path("included"), r.s.path("excludes"));
    std::fs::write(&excludes, "").unwrap();
    let config = format!("[core]\n\texcludesFile = {}\n", excludes.display());
    std::fs::write(&included, config).unwrap();
    let include = included.display().to_string();
    r.s.git(&r.client, &["config", "include.path", &include]);
    let asks = |r: &Remote| {
        let (out, runs) = logged(r, &log, &path, &["-l", "printk"]);
        assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
        runs.iter().any(|r| r.contains("status"))
    };
    assert!(asks(&r), "the baseline");
    assert!(!asks(&r), "the record");
    for file in [&excludes, &included] {
        let mut text = std::fs::read_to_string(file).unwrap();
        text.push_str("# changed\n");
        std::fs::write(file, text).unwrap();
        assert!(asks(&r), "{} changed", file.display());
        assert!(!asks(&r), "the new record");
    }
}

/// A config file that `include.path` or `includeIf` names is stamped
/// even when it is missing or empty, and so are the worktree's own config
/// file and the system one: once one sets `core.autocrlf`, the next
/// search asks git again, and falls back with the warning.
#[test]
fn a_config_file_without_settings_is_stamped() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let search = |r: &Remote| {
        let (out, runs) = logged(r, &log, &path, &["-l", "printk"]);
        assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
        (runs.iter().any(|r| r.contains("status")), stderr(&out))
    };
    let git = r.client.join(".git");
    let at = |rel: &str| r.s.path(rel).display().to_string();
    let gitdir = format!("includeIf.gitdir:{}/.path", r.client.display());
    std::fs::write(r.s.path("empty"), "").unwrap();
    let outer = format!("[include]\n\tpath = {}\n", at("inner"));
    std::fs::write(r.s.path("outer"), outer).unwrap();
    // The key and value set, and the file whose text decides.
    let cases = [
        ("include.path", at("missing"), r.s.path("missing")),
        ("include.path", at("empty"), r.s.path("empty")),
        ("include.path", "relative".into(), git.join("relative")),
        ("include.path", "~/at-home".into(), r.s.path("home/at-home")),
        (&gitdir, at("if"), r.s.path("if")),
        ("include.path", at("outer"), r.s.path("inner")),
    ];
    let converts = "warning: local changes are ignored (git converts files (core.autocrlf=true))";
    for (key, value, file) in cases {
        r.s.git(&r.client, &["config", "--add", key, &value]);
        assert!(search(&r).0, "the baseline");
        assert!(!search(&r).0, "the record");
        std::fs::write(&file, "[core]\n\tautocrlf = true\n").unwrap();
        let (asked, text) = search(&r);
        assert!(asked && text.starts_with(converts), "{key} {value}: {text}");
        std::fs::write(&file, "").unwrap();
    }
    // The worktree's config file, missing, and the system one, empty.
    r.s.git(&r.client, &["config", "extensions.worktreeConfig", "true"]);
    for file in [git.join("config.worktree"), r.s.path("gitconfig-system")] {
        assert!(search(&r).0, "the baseline");
        assert!(!search(&r).0, "the record");
        std::fs::write(&file, "[core]\n\tautocrlf = true\n").unwrap();
        let (asked, text) = search(&r);
        assert!(
            asked && text.starts_with(converts),
            "{}: {text}",
            file.display()
        );
        std::fs::write(&file, "").unwrap();
    }
    // The attributes file that one of them sets, missing.
    let attributes = r.s.path("attributes").display().to_string();
    r.s.git(&r.client, &["config", "core.attributesFile", &attributes]);
    assert!(search(&r).0, "the baseline");
    assert!(!search(&r).0, "the record");
    std::fs::write(&attributes, "*.c ident\n").unwrap();
    let (asked, text) = search(&r);
    let applies = "warning: local changes are ignored (git converts files (the attribute ident \
                   applies to a.c))";
    assert!(asked && text.starts_with(applies), "{text}");
}

/// A file that `include.path` names in place of another while git runs
/// for the baseline: the client reads its settings again once git is
/// done, saves no record when they differ, and says so; the next
/// search asks git again and sees what that file sets.
#[test]
fn a_config_file_listed_while_git_runs_is_seen() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let (a, b) = (r.s.path("a").display().to_string(), r.s.path("b"));
    r.s.git(&r.client, &["config", "include.path", &a]);
    // Right after git runs, `b` replaces `a`.
    let client = r.client.display().to_string();
    let racing = first_on_path(&r, "racing", |real| {
        let (real, b) = (real.display(), b.display());
        let listed = r.s.path("listed");
        let listed = listed.display();
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*status*)\n    '{real}' \"$@\" > '{listed}'; rc=$?\n    \
             '{real}' -C '{client}' config include.path '{b}'\n    cat '{listed}'; exit $rc ;;\n\
             esac\nexec '{real}' \"$@\"\n"
        )
    });
    let (first, _) = logged(&r, &log, &racing, &["-l", "printk"]);
    assert_eq!(stdout(&first), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
    std::fs::write(&b, "[core]\n\tautocrlf = true\n").unwrap();
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    let converts = "warning: local changes are ignored (git converts files (core.autocrlf=true))";
    let text = stderr(&out);
    assert!(
        runs.iter().any(|r| r.contains("status")) && text.starts_with(converts),
        "{text}"
    );
    let text = stderr(&first);
    let tail = "; git's config files changed while git ran; the next search asks git again\n";
    assert!(text.ends_with(tail), "{text}");
}

/// The variables that choose which config and attributes files git reads
/// are kept in the record: a search under another value of one asks git
/// again and names it, and one that turns on a system config file that
/// sets `core.autocrlf` falls back with the warning.
#[test]
fn another_choice_of_config_files_asks_git_again() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let search = |env: &[(&str, &str)]| {
        let (out, runs) = logged_env(&r, &log, &path, env, &["-l", "printk"]);
        assert_eq!(stdout(&out), "a.c\ndir/b.c\ndir/sub/c.h\ne.c\n");
        (runs.iter().any(|r| r.contains("status")), out)
    };
    let system = r.s.path("gitconfig-system");
    std::fs::write(&system, "[core]\n\tautocrlf = true\n").unwrap();
    let off = [("GIT_CONFIG_NOSYSTEM", "1")];
    assert!(search(&off).0, "the baseline");
    assert!(!search(&off).0, "the record");
    let (asked, out) = search(&[]);
    let converts = "warning: local changes are ignored (git converts files (core.autocrlf=true))";
    assert!(
        asked && stderr(&out).starts_with(converts),
        "{}",
        stderr(&out)
    );
    std::fs::write(&system, "").unwrap();
    assert!(search(&[]).0, "the baseline");
    let (empty, other) = (r.s.path("empty"), r.s.path("other"));
    std::fs::write(&empty, "").unwrap();
    std::fs::create_dir(&other).unwrap();
    let (empty, other) = (empty.display().to_string(), other.display().to_string());
    let mut env = Vec::new();
    for (var, value) in [
        ("GIT_CONFIG_SYSTEM", empty.as_str()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", empty.as_str()),
        ("HOME", other.as_str()),
        ("XDG_CONFIG_HOME", other.as_str()),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_ATTR_SOURCE", "HEAD"),
    ] {
        env.push((var, value));
        let (asked, out) = search(&env);
        assert!(asked, "{var}");
        asked_again(&r, &out, &format!("{var} changed"));
        assert!(!search(&env).0, "{var}: the new record");
    }
}
/// Searches started together in one checkout ask git once: the others
/// wait for the first, then read what it saved. Each answers right. A
/// search that waits past the bound asks git as well, and says so under
/// verbose. A watchman that is slow to answer makes a search ask git too,
/// as it does anywhere, whether it reads the record first or not. So at
/// most one search asks for want of a record without giving up (exactly
/// one when no watchman was late), and every other ask is explained.
#[test]
fn searches_started_together_ask_git_once() {
    let r = Remote::new(&FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let log = r.s.path("git.log");
    // A slow `status`, so that the searches overlap.
    let path = first_on_path(&r, "slow", |real| {
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in\n*status*) sleep 0.5 ;;\nesac\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        )
    });
    // The server answers a first query slowly: a search that skips local
    // changes warms it, and the four then reach git together.
    let warm =
        r.s.fmgrep(&r.client)
            .env("FMGREP_SERVER", &r.addr)
            .args(["--ignore-local-changes", "-l", "printk"])
            .output()
            .unwrap();
    assert!(warm.status.success());
    daemon.watch(&r.client);
    let children: Vec<_> = (0..4)
        .map(|_| {
            let mut cmd = r.s.fmgrep(&r.client);
            cmd.env("WATCHMAN_SOCK", &daemon.sock)
                .env("FMGREP_SERVER", &r.addr)
                .env("PATH", &path)
                .env("FMGREP_VERBOSE", "1")
                .args(["-l", "printk"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let want = stdout(&r.oracle("", &["-l", "printk"]));
    let ask = format!(
        "warning: asked git what differs from the served commit {} (no record of an earlier \
         search; took ",
        &r.commit[..7]
    );
    // An ask whose reason is a watchman that was too slow, whether it
    // came before or after the search read the record.
    let came_late = |l: &&str| l.starts_with("warning:") && l.contains(" did not answer within ");
    let (mut asked, mut asked_alone, mut lates) = (0, 0, 0);
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert_eq!(stdout(&out), want);
        let text = stderr(&out);
        let count = |start: &str| text.lines().filter(|l| l.starts_with(start)).count();
        let first = count(&ask);
        let late = text.lines().filter(came_late).count();
        let gave_up = text.lines().any(|l| {
            l.starts_with("note: another search held ")
                && l.ends_with(" for 2 s; asked git as well")
        });
        // Every warning is one of the two asks, and a search asks once.
        assert_eq!(count("warning:"), first + late, "{text}");
        assert!(first + late <= 1, "{text}");
        asked += first + late;
        lates += late;
        // Under load, asks that the lock does not prevent are a search
        // that gave up waiting and one whose watchman was slow.
        if first == 1 && !gave_up {
            asked_alone += 1;
        }
    }
    // The first search may itself have a late watchman, and then its ask
    // is explained by that and not by the missing record.
    assert!(asked_alone <= 1, "one search asked git within the bound");
    if lates == 0 {
        assert_eq!(asked_alone, 1, "one search asked git within the bound");
    }
    let runs = std::fs::read_to_string(&log).unwrap();
    let statuses = runs.lines().filter(|l| l.contains("status")).count();
    assert_eq!(statuses, asked, "{runs}");
}

/// A search that cannot take the lock of its checkout asks git all the
/// same: after 2 s when another holds it, at once when the file cannot be
/// opened. Verbose says so.
#[test]
fn a_lock_that_is_held_or_unusable_does_not_stop_the_ask() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let verbose = [("FMGREP_VERBOSE", "1")];
    let (out, _) = logged_env(&r, &log, &path, &verbose, &["-l", "printk"]);
    let text = stderr(&out);
    let record = PathBuf::from(text.rsplit("record ").next().unwrap().trim());
    let lock = PathBuf::from(format!("{}.lock", record.display()));
    assert!(lock.is_file(), "{text}");
    let held = std::fs::File::open(&lock).unwrap();
    held.lock().unwrap();
    std::fs::remove_file(&record).unwrap();
    let started = std::time::Instant::now();
    let (out, runs) = logged_env(&r, &log, &path, &verbose, &["-l", "printk"]);
    assert!(started.elapsed() >= std::time::Duration::from_secs(2));
    assert!(runs.iter().any(|r| r.contains("status")), "{runs:?}");
    let text = stderr(&out);
    let note = format!(
        "note: another search held {} for 2 s; asked git as well",
        lock.display()
    );
    assert!(text.lines().any(|l| l == note), "{text}");
    // The ask warns as any other does.
    let asked = format!(
        "warning: asked git what differs from the served commit {} (no record of an earlier \
         search; took ",
        &r.commit[..7]
    );
    assert!(text.lines().any(|l| l.starts_with(&asked)), "{text}");
    drop(held);
    // A directory where the lock file goes: it cannot be opened.
    std::fs::remove_file(&record).unwrap();
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let (out, runs) = logged_env(&r, &log, &path, &verbose, &["-l", "printk"]);
    assert!(runs.iter().any(|r| r.contains("status")), "{runs:?}");
    let text = stderr(&out);
    let note = format!("note: cannot lock {} (", lock.display());
    assert!(text.lines().any(|l| l.starts_with(&note)), "{text}");
    assert!(text.lines().any(|l| l.starts_with(&asked)), "{text}");
    assert_eq!(stdout(&out), stdout(&r.oracle("", &["-l", "printk"])));
}

/// With `GIT_ATTR_SOURCE` set, attributes come from a tree, so a commit
/// can change what converts: git is asked again.
#[test]
fn a_commit_asks_git_again_while_attributes_follow_head() {
    let r = Remote::new(&FILES);
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (log, path) = logging_git(&r);
    let env = [("GIT_ATTR_SOURCE", "HEAD")];
    logged_env(&r, &log, &path, &env, &["-l", "printk"]);
    r.s.commit(&r.client, "again");
    daemon.watch(&r.client);
    let (out, runs) = logged_env(&r, &log, &path, &env, &["-l", "printk"]);
    assert!(bare(runs).iter().any(|r| r.starts_with("status")));
    assert_eq!(stdout(&out), stdout(&r.oracle("", &["-l", "printk"])));
}

fn kept_terms(r: &Remote) -> Option<Vec<String>> {
    let root = std::fs::canonicalize(&r.client).unwrap();
    let cache = Cache::read(&r.cache_file(), root.to_str().unwrap()).unwrap();
    let record = cache.commits.first().expect("a record was saved");
    record.inputs.prune.clone()
}

/// Ignore rules are kept at the first git ask, updated without git when
/// watchman reports an ignore file, and cleared when a `!` line appears.
#[test]
fn a_record_keeps_the_ignore_rules_as_terms() {
    let r = Remote::new(&FILES);
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    let terms = |t: &[&str]| Some(t.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
    r.s.write(
        &r.client,
        &[(".gitignore", "out/\n"), ("dir/.ignore", "/gen\n")],
    );
    assert!(
        logged(&r, &log, &path, &["-l", "printk"])
            .1
            .iter()
            .any(|r| r.contains("status"))
    );
    assert_eq!(kept_terms(&r), terms(&["**/out/**", "dir/gen/**"]));
    r.s.write(&r.client, &[(".gitignore", "out/\nbuild/\n")]);
    assert!(logged(&r, &log, &path, &["-l", "printk"]).1.is_empty());
    assert_eq!(
        kept_terms(&r),
        terms(&["**/build/**", "**/out/**", "dir/gen/**"])
    );
    r.s.write(&r.client, &[("dir/.ignore", "/gen\n!gen/keep\n")]);
    assert!(logged(&r, &log, &path, &["-l", "printk"]).1.is_empty());
    assert_eq!(kept_terms(&r), None);
}

fn agrees(r: &Remote, log: &Path, path: &str) -> Vec<String> {
    let args = ["-l", "printk"];
    let (out, runs) = logged(r, log, path, &args);
    assert_eq!(
        stdout(&out),
        stdout(&r.oracle("", &args)),
        "{}",
        stderr(&out)
    );
    runs
}

fn with<'a>(rest: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    FILES.iter().chain(rest).copied().collect()
}

/// Git is asked for the attributes of the commit and of the index only where
/// a `.gitattributes` of the work tree differs from the index: no
/// `check-attr` run on the normal path, two where the file is deleted.
#[test]
fn the_attributes_of_the_commit_are_asked_only_where_the_file_differs() {
    let files = with(&[(".gitattributes", "*.c eol=lf\n")]);
    let args = ["-l", "printk"];
    let check = |runs: &[String]| {
        runs.iter()
            .filter(|r| r.contains("check-attr"))
            .cloned()
            .collect::<Vec<_>>()
    };
    let r = Remote::new(&files);
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[("a.c", "none\n")]);
    let (out, runs) = logged(&r, &log, &path, &args);
    assert_eq!(check(&runs), Vec::<String>::new(), "{out:?}");
    // One daemon at a time.
    drop(r);
    let r = Remote::new(&files);
    let (log, path) = logging_git(&r);
    std::fs::remove_file(r.client.join(".gitattributes")).unwrap();
    r.s.write(&r.client, &[("a.c", "none\n")]);
    let (out, runs) = logged(&r, &log, &path, &args);
    assert!(!stderr(&out).contains("ignored"), "{}", stderr(&out));
    let checks = check(&runs);
    assert_eq!(checks.len(), 2, "{runs:?}");
    assert!(
        checks[0].contains(&format!("--source {}", r.commit)),
        "{checks:?}"
    );
    assert!(checks[1].contains("--cached"), "{checks:?}");
    // HEAD is not the served commit: the index holds its attributes. A local
    // commit adds `ident`, the file is checked out again, and the
    // attributes file is deleted.
    drop(r);
    let r = Remote::new(&with(&[("a.txt", "printk a $Id$\n")]));
    let (log, path) = logging_git(&r);
    let c = &r.client;
    r.s.write(c, &[(".gitattributes", "*.txt ident\n")]);
    r.s.commit(c, "ident");
    std::fs::remove_file(c.join("a.txt")).unwrap();
    r.s.git(c, &["checkout", "--", "a.txt"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    r.s.git(c, &["update-index", "-q", "--refresh"]);
    std::fs::remove_file(c.join(".gitattributes")).unwrap();
    let (out, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    let why = "git converts files (the attribute ident applies to a.txt)";
    assert_eq!(stderr(&out), crate::remote::ignored(why));
    assert_eq!(check(&runs).len(), 2, "{runs:?}");
}

/// Build output below an ignored directory is excluded by watchman so 16,000
/// files stay off git, while ignore files inside it remain reported. A `!` line
/// in one of them does not turn pruning off: neither git nor ripgrep reads an
/// ignore file inside an excluded directory.
#[test]
fn build_output_in_an_ignored_directory_does_not_send_the_clone_to_git() {
    let r = Remote::new(&with(&[(".gitignore", "out/\n")]));
    let Some(daemon) = &r.daemon else {
        return;
    };
    let (log, path) = logging_git(&r);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    std::fs::create_dir_all(r.client.join("out/obj")).unwrap();
    for i in 0..16_000 {
        std::fs::write(r.client.join(format!("out/obj/{i}.o")), "printk obj\n").unwrap();
    }
    // The build is over before the edits: on macOS a burst this size
    // overflows FSEvents, which drops events and says so only after a
    // later cookie, so an edit made in the burst's tail can be missing from
    // a synced query until watchman recrawls.
    daemon.watch(&r.client);
    r.s.write(
        &r.client,
        &[
            ("out/.gitignore", "*\n"),
            ("out/.hidden/.gitignore", "*\n"),
            ("a.c", "none\n"),
        ],
    );
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(
        &r.client,
        &[("out/obj/new.c", "printk new\n"), ("e.c", "none\n")],
    );
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(&r.client, &[("out/.hidden/.gitignore", "!keep\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    assert_eq!(kept_terms(&r), Some(vec!["**/out/**".to_owned()]));
}

/// Adding or removing an ignore rule hides or reveals files under it without
/// needing a git run, and refreshes cleanly on a later git run.
#[test]
fn a_rule_that_changes_shows_and_hides_the_files_it_governs() {
    let r = Remote::new(&with(&[("out/a.c", "printk tracked\n")]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    r.s.write(
        &r.client,
        &[(".gitignore", "out/\n"), ("out/a.c", "printk edited\n")],
    );
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    assert_eq!(kept_terms(&r), Some(vec!["**/out/**".to_owned()]));
    r.s.write(&r.client, &[("out/a.c", "printk again\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(
        &r.client,
        &[(".gitignore", "\n"), ("out/new.c", "printk new\n")],
    );
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(&r.client, &[("out/next.c", "printk next\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(&r.client, &[(".gitignore", "out/\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(
        &r.client,
        &[(".gitignore", "\n"), (".git/info/exclude", "# no rule\n")],
    );
    assert!(!agrees(&r, &log, &path).is_empty(), "info/exclude moved");
    r.s.write(&r.client, &[("out/last.c", "printk last\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// ripgrep stops the `.gitignore` of the checkout at a repository that
/// appears below it, where its watchman terms do not: the ignored folder of
/// the new repository is searched, with no git run.
#[test]
fn an_ignored_folder_of_a_nested_repository_is_searched() {
    let r = Remote::new(&with(&[(".gitignore", "out/\n")]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    // No template: the new repository has no info/exclude of its own, which
    // would put its whole folder on the skip list by itself.
    r.s.git(&r.client, &["init", "-q", "--template=", "s1"]);
    r.s.write(&r.client, &[("s1/out/x.c", "printk nested\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
    r.s.write(&r.client, &[("s1/out/y.c", "printk again\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// A rule of an ignore file that git ignores (a personal `.ignore`) hides
/// tracked files from ripgrep, but git status lists no skip entry for them:
/// their edits and deletions are still seen, with no git run.
#[test]
fn a_rule_of_an_ignore_file_that_git_does_not_list_hides_tracked_files() {
    let r = Remote::new(&with(&[
        (".gitignore", "/.ignore\n"),
        ("src/x.c", "printk src\n"),
        ("src/y.c", "printk y\n"),
    ]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[(".ignore", "src/\n")]);
    // Git lists no `.ignore`: the files of src/ are answered as served, until edited.
    let (_, runs) = logged(&r, &log, &path, &["-l", "printk"]);
    assert!(!runs.is_empty(), "git is asked once");
    // Its own rule makes no term; the `.gitignore`'s rule does.
    assert_eq!(kept_terms(&r), Some(vec![".ignore/**".to_owned()]));
    r.s.write(&r.client, &[("src/x.c", "none\n")]);
    std::fs::remove_file(r.client.join("src/y.c")).unwrap();
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// A git-ignored `.ignore` that hides no tracked file leaves the terms of the
/// other ignore files in place, and the search still sees what its rule hides.
#[test]
fn a_git_ignored_ignore_file_leaves_the_terms_of_the_others() {
    let r = Remote::new(&with(&[(".gitignore", "/.ignore\nout/\n")]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[(".ignore", "*.log\n")]);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    assert!(kept_terms(&r).is_some_and(|t| t.contains(&"**/out/**".to_owned())));
    assert!(kept_terms(&r).is_some_and(|t| !t.iter().any(|x| x.contains("log"))));
    r.s.write(&r.client, &[("e.log", "printk\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// A UTF-8 byte order mark before the `!` of a git-ignored `.ignore` is a
/// negation all the same: pruning is off.
#[test]
fn a_negation_after_a_byte_order_mark_turns_pruning_off() {
    let r = Remote::new(&with(&[
        (".gitignore", "/out/*\n/.ignore\n"),
        ("out/keep/deep/k.c", "none\n"),
    ]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[(".ignore", "\u{feff}!out/keep/\n")]);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    assert_eq!(kept_terms(&r), None, "a negation turns pruning off");
    r.s.write(&r.client, &[("out/keep/deep/k.c", "printk edited\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// An ignore file in an ignored folder hides no tracked file: pruning stays.
#[test]
fn an_ignore_file_of_an_ignored_folder_keeps_the_terms() {
    let r = Remote::new(&with(&[(".gitignore", "out/\n")]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(
        &r.client,
        &[("out/.gitignore", "*\n"), ("venv/.gitignore", "*\n")],
    );
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    assert!(kept_terms(&r).is_some_and(|t| t.contains(&"**/out/**".to_owned())));
}

/// An untracked ignore file that git status lists, beside a tracked file, is
/// on the skip list: pruning stays.
#[test]
fn an_untracked_ignore_file_beside_a_tracked_file_keeps_the_terms() {
    let r = Remote::new(&with(&[
        (".gitignore", "out/\n"),
        ("src/x.c", "printk src\n"),
    ]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[("src/.ignore", "*.zz\n")]);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    let terms = ["**/out/**", "src/**/*.zz/**"].map(str::to_owned).to_vec();
    assert_eq!(kept_terms(&r), Some(terms), "its own rule makes a term");
}

/// A `!` line in an ignore file that git ignores disables pruning so edits to
/// re-included files remain seen.
#[test]
fn a_negation_in_an_ignore_file_that_git_does_not_list_is_seen() {
    let r = Remote::new(&with(&[
        (".gitignore", "/out/*\n/.ignore\n"),
        ("out/keep/deep/k.c", "none\n"),
    ]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.write(&r.client, &[(".ignore", "!out/keep/\n")]);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    assert_eq!(kept_terms(&r), None, "a negation turns pruning off");
    r.s.write(&r.client, &[("out/keep/deep/k.c", "printk edited\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}

/// Ignore terms match case-sensitively: `/tmp/` does not hide `Tmp/sub/t.c`.
#[test]
fn a_directory_that_differs_from_a_rule_in_case_only_is_reported() {
    let r = Remote::new(&with(&[("Tmp/sub/t.c", "printk upper\n")]));
    if r.daemon.is_none() {
        return;
    }
    let (log, path) = logging_git(&r);
    r.s.git(&r.client, &["config", "core.ignorecase", "false"]);
    r.s.write(&r.client, &[(".git/info/exclude", "/tmp/\n")]);
    assert!(!agrees(&r, &log, &path).is_empty(), "git is asked once");
    r.s.write(&r.client, &[("Tmp/sub/t.c", "none\n")]);
    assert_eq!(agrees(&r, &log, &path), Vec::<String>::new());
}
