use serde_json::json;

use super::*;

fn token(clock: &str) -> Token {
    Token {
        sock: "/run/watchman/sock".into(),
        watch: "/src".into(),
        relative: "linux".into(),
        clock: clock.into(),
    }
}

fn index(dir: &str, started_ns: i64) -> Index {
    Index {
        dir: dir.into(),
        started_ns,
    }
}

#[test]
fn loads_ask_from_50_000_docs() {
    assert_eq!(MIN_DOCS, 50_000);
    crate::tests::ASK_FROM.set(Some(10));
    assert!(!due(9) && due(10));
    crate::tests::ASK_FROM.set(None);
    assert!(!due(usize::MAX), "tests ask only when told");
}

#[test]
fn the_cap_is_where_the_stat_pass_gets_cheaper() {
    assert_eq!(reported_cap(1_250_000), 156_250);
    assert_eq!(reported_cap(10), 64, "a small tree's floor");
}

#[test]
fn the_cache_file_is_named_by_its_tree() {
    let tmp = tempfile::tempdir().unwrap();
    crate::tests::CACHE.set(Some(tmp.path().into()));
    let one = path("/src/linux").unwrap();
    assert_eq!(one.parent(), Some(tmp.path()));
    let name = one.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("linux-") && name.ends_with(".bin") && name.len() == 26,
        "{name}"
    );
    assert_eq!(fnv(b""), 0xcbf2_9ce4_8422_2325, "FNV-1a's offset basis");
    assert_eq!(fnv(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_ne!(one, path("/src/linux2").unwrap());
    assert_eq!(path("/").unwrap().file_name().unwrap().len(), 25);
    crate::tests::CACHE.set(None);
    assert_eq!(path("/src/linux"), None);
}

#[test]
fn a_record_is_used_only_by_its_index_build() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    crate::tests::CACHE.set(Some(cache.clone()));
    let (root, tree) = (Path::new("/src/linux"), "/src/linux");
    let idx = index("/src/linux/.fmgrep", 7);
    let baseline = vec!["a.c".to_owned(), "new".to_owned()];
    save(root, &idx, token("c:1:2"), baseline.clone(), 64, false).unwrap();
    let record = index_record(tree, &idx).unwrap();
    assert_eq!(record.token, token("c:1:2"));
    assert_eq!(record.baseline, Some(baseline));
    assert_eq!(
        std::fs::read_dir(&cache).unwrap().count(),
        1,
        "no temp left"
    );
    let rebuilt = index_record(tree, &index("/src/linux/.fmgrep", 8));
    assert!(
        rebuilt
            .unwrap_err()
            .ends_with(" was written for another index build")
    );
    let other = index_record(tree, &index("/src/other/.fmgrep", 7));
    assert_eq!(other.unwrap_err(), "no record of an earlier search");
    let file = path(tree).unwrap();
    let good = std::fs::read(&file).unwrap();
    // A file that is cut, changed or of another version is not used, and
    // the next save replaces it.
    let mut next = good.clone();
    next[8] += 1;
    for (bad, why) in [
        (&good[..good.len() - 1], " is malformed ("),
        (b"", " is malformed ("),
        (b"{\"v\":2}", " is malformed ("),
        (&next[..], " was written by another fmgrep version"),
    ] {
        std::fs::write(&file, bad).unwrap();
        let err = index_record(tree, &idx).unwrap_err();
        assert!(err.contains(why), "{err}");
    }
    save(root, &idx, token("c:1:3"), vec![], 64, false).unwrap();
    assert_eq!(index_record(tree, &idx).unwrap().token, token("c:1:3"));
    // The files of 0.2.0 are not read, nor touched.
    let old = cache.join(format!("linux-{:016x}.json", fnv(b"old")));
    std::fs::write(&old, br#"{"v":2}"#).unwrap();
    assert!(index_record(tree, &index("/x", 1)).is_err());
    assert_eq!(std::fs::read(&old).unwrap(), br#"{"v":2}"#);
    let many: Vec<String> = (0..65).map(|i| format!("n{i}.c")).collect();
    save(root, &idx, token("c:1:4"), many, 64, false).unwrap();
    assert_eq!(
        index_record(tree, &idx).unwrap().baseline,
        None,
        "past the cap"
    );
}

/// A search that cannot ask watchman says why once for each checkout,
/// served commit and reason: another reason or commit says it again, and
/// so does one after watchman answered; a note that is damaged, or that
/// cannot be written, keeps nothing.
#[test]
fn a_reason_is_said_once_for_a_checkout_and_a_commit() {
    let tmp = tempfile::tempdir().unwrap();
    crate::tests::CACHE.set(Some(tmp.path().join("cache")));
    let src = Path::new("/src/linux");
    let (a, b) = (Of::commit(&"a".repeat(40)), Of::commit(&"b".repeat(40)));
    let say = |of: &Of, why: &str| match unsaid(src, of, why) {
        Some(keep) => {
            keep();
            true
        }
        None => false,
    };
    assert!(say(&a, "no daemon"), "the first time");
    assert!(!say(&a, "no daemon"), "the same reason, the same commit");
    assert!(say(&a, "too late"), "another reason");
    assert!(say(&a, "no daemon"), "back to the first one");
    assert!(say(&b, "no daemon"), "another commit");
    assert!(!say(&b, "no daemon"));
    assert!(say(&a, "no daemon"), "the commit moved back");
    assert!(unsaid(Path::new("/src/other"), &a, "no daemon").is_some());
    let file = path("/src/linux").unwrap();
    assert_eq!(
        std::fs::read_dir(tmp.path().join("cache")).unwrap().count(),
        1,
        "the note is in the cache file"
    );
    forget(src);
    assert!(say(&a, "no daemon"), "watchman answered in between");
    assert!(!say(&a, "no daemon"));
    for bad in [&b"{"[..], br#"{"v":1}"#, b""] {
        std::fs::write(&file, bad).unwrap();
        assert!(say(&a, "no daemon"), "{bad:?}");
    }
    // A note that cannot be written says nothing, and the next search
    // says it again.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(unsaid(src, &a, "no daemon").is_some());
    unsaid(src, &a, "no daemon").unwrap()();
    assert!(unsaid(src, &a, "no daemon").is_some());
    crate::tests::CACHE.set(None);
    assert!(unsaid(src, &a, "no daemon").is_some(), "no cache directory");
}

/// A pin keeps one commit per checkout and server, in the cache file of
/// the checkout; a cache that cannot be used has none.
#[test]
fn a_pin_keeps_the_served_commit_of_a_checkout_and_a_server() {
    let tmp = tempfile::tempdir().unwrap();
    crate::tests::CACHE.set(Some(tmp.path().into()));
    let (src, addr) = (Path::new("/src/linux"), "h:7");
    let full = |id: &str| id.len() == 40;
    let id = "a".repeat(40);
    assert_eq!(pinned(src, addr, full), Pinned::Missing);
    pin(src, addr, Some(&id)).unwrap();
    assert_eq!(pinned(src, addr, full), Pinned::Commit(id.clone()));
    assert_eq!(pinned(src, "h:8", full), Pinned::Missing, "another server");
    assert_eq!(pinned(Path::new("/src/l2"), addr, full), Pinned::Missing);
    assert_eq!(
        std::fs::read_dir(tmp.path()).unwrap().count(),
        1,
        "no temp left"
    );
    let file = record_path(src).unwrap();
    pin(src, addr, None).unwrap();
    assert_eq!(pinned(src, addr, full), Pinned::Missing, "removed");
    pin(src, addr, None).unwrap();
    std::fs::write(&file, b"garbage").unwrap();
    match pinned(src, addr, full) {
        Pinned::Damaged(got) => {
            let want = format!("{} is malformed (not an fmgrep cache file)", file.display());
            assert_eq!(got, want);
        }
        got => panic!("{got:?}"),
    }
    std::fs::remove_file(&file).unwrap();
    assert_eq!(
        pinned(src, addr, full),
        Pinned::Missing,
        "no file is no damage"
    );
    pin(src, addr, Some("HEAD")).unwrap();
    match pinned(src, addr, full) {
        Pinned::Damaged(got) => assert!(got.contains("not a git commit id"), "{got}"),
        got => panic!("{got:?}"),
    }
}

#[test]
fn a_record_that_cannot_be_saved_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    crate::tests::CACHE.set(None);
    let saved = || {
        let saved = save(
            Path::new("/src"),
            &index("/i", 1),
            token("c:1:2"),
            vec![],
            64,
            false,
        );
        saved.expect_err("the record is not saved")
    };
    let none = "cannot save the watchman token (no cache directory: set XDG_CACHE_HOME or \
                HOME); the next search checks again";
    assert_eq!(saved(), none);
    let file = tmp.path().join("file");
    std::fs::write(&file, b"").unwrap();
    crate::tests::CACHE.set(Some(file.join("fmgrep")));
    let got = saved();
    assert!(
        got.starts_with("cannot save ") && got.contains("/file/fmgrep/src-"),
        "{got:?}"
    );
}

#[cfg(unix)]
mod watchman_tests {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::tests::watchman::Daemon;
    use fmgrep_watchman::fake::Fake;
    use fmgrep_watchman::{Watchman, ticked};

    /// Under load.
    const SLACK: Duration = Duration::from_millis(1500);

    /// A daemon on a socket in `dir` that watches `/w`, answers clocks, and
    /// fails every query as a sync that timed out, as a real daemon does
    /// when it is late.
    fn fake(dir: &Path) -> Fake {
        let ticks = std::sync::atomic::AtomicUsize::new(10);
        Fake::start(dir, move |cmd| match cmd[0].as_str().unwrap() {
            "watch-list" => json!({"roots": ["/w"]}),
            "get-config" => json!({"config": {}}),
            "clock" => json!({"clock": format!("c:1:{}", ticks.fetch_add(1, Ordering::Relaxed))}),
            _ => json!({"error": "synchronization failed: syncToNow: timed out \\
                waiting for cookie file to be observed by watcher: Timer expired."}),
        })
    }

    /// A token of the fake on `sock`, of the tree `/w/sub`.
    fn faked(sock: &Path) -> Token {
        Token {
            sock: sock.to_str().unwrap().into(),
            watch: "/w".into(),
            relative: "sub".into(),
            clock: "c:1:1".into(),
        }
    }

    /// A private daemon of this test, which this thread finds; `None`
    /// without watchman.
    fn live() -> Option<Daemon> {
        let daemon = Daemon::start()?;
        crate::tests::WATCHMAN.set(Some(daemon.sock.clone()));
        Some(daemon)
    }

    fn at(daemon: &Daemon) -> Watchman {
        Watchman::at(daemon.sock.clone(), Duration::from_secs(5))
    }

    fn canonical(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    fn put(root: &Path, rel: &str) {
        std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
        std::fs::write(root.join(rel), rel).unwrap();
    }

    /// A token of the watch `w` for the tree `w/sub`, then the paths
    /// changed since it, relative to the tree; a restart and a watch gone
    /// are refused.
    #[test]
    fn watchman_client_speaks_the_protocol() {
        let Some(mut daemon) = live() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let (watch, root) = (canonical(tmp.path()), canonical(tmp.path()).join("sub"));
        std::fs::create_dir(&root).unwrap();
        daemon.watch(&watch);
        let marked = at(&daemon).mark(&root).expect("a clock");
        let w = watch.to_str().unwrap();
        assert_eq!(
            (marked.watch.as_str(), marked.relative.as_str()),
            (w, "sub")
        );
        assert_eq!(Path::new(&marked.sock), daemon.sock);
        daemon.sent();
        put(&root, "a.c");
        put(&root, "d/x.c");
        put(&watch, "beside.c");
        let since = |root: &Path| {
            at(&daemon)
                .warm(&marked, root, None)
                .map(|(_, files)| files)
        };
        // Watchman lists the paths in no set order.
        let mut paths = since(&root).unwrap();
        paths.sort();
        assert_eq!(paths, ["a.c", "d", "d/x.c"]);
        assert_eq!(daemon.sent(), ["clock", "query"]);
        let another = since(&watch).unwrap_err();
        assert_eq!(another, "the token watches another root");
        daemon.unwatch(&watch);
        let gone = since(&root).unwrap_err();
        assert!(
            gone.contains("added the watch again"),
            "the watch is gone: {gone}"
        );
        daemon.watch(&watch);
        let restarted = since(&root).unwrap_err();
        assert!(restarted.contains("restarted"), "{restarted}");
        let marked = at(&daemon).mark(&root).unwrap();
        daemon.restart();
        daemon.watch(&watch);
        let restarted = at(&daemon).warm(&marked, &root, None).unwrap_err();
        assert!(restarted.contains("restarted"), "{restarted}");
        daemon.stop();
        let none = at(&daemon);
        let gone = none.mark(&root).unwrap_err();
        assert!(
            gone.starts_with("no watchman daemon answers on ") && gone.ends_with(')'),
            "{gone}"
        );
        assert!(!none.late(), "a daemon gone is not late");
    }

    /// Where no watch covers the tree, watchman is asked to watch it; else
    /// the token belongs to the deepest watch above it, `w`, not the
    /// tree's parent nor `w/subway`; no token where ignore_dirs hide part
    /// of the tree.
    #[test]
    fn watchman_takes_a_token_of_a_watch_already_there() {
        let Some(daemon) = live() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let top = canonical(tmp.path());
        let root = top.join("w/sub");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(top.join("w/subway")).unwrap();
        let watched = |t: &Token| (t.watch.clone(), t.relative.clone());
        let mark = || at(&daemon).mark(&root);
        let marked = mark().expect("asked to watch it");
        let tree = root.to_str().unwrap().to_owned();
        assert_eq!(
            watched(&marked),
            (tree, String::new()),
            "the tree is the watch"
        );
        let asked = [
            "watch-list",
            "watch-project",
            "get-config",
            "clock",
            "clock",
        ];
        assert_eq!(daemon.sent(), asked);
        assert!(at(&daemon).warm(&marked, &root, None).is_ok());
        daemon.unwatch(&root);
        // Inner first: watch-project takes a watch above, when there is one.
        for dir in [&top.join("w/subway"), &top.join("w"), &top] {
            daemon.watch(dir);
        }
        assert_eq!(daemon.roots().len(), 3);
        let marked = mark().expect("a token of the watch above");
        let w = top.join("w");
        let above = (w.to_str().unwrap().to_owned(), "sub".to_owned());
        assert_eq!(watched(&marked), above);
        let two_clocks = ["watch-list", "get-config", "clock", "clock"];
        assert_eq!(daemon.sent(), two_clocks, "no watch-project");
        daemon.unwatch(&top);
        // Watchman reads ignore_dirs when it adds the watch.
        let configured = |config: &str| {
            daemon.unwatch(&w);
            std::fs::write(w.join(".watchmanconfig"), config).unwrap();
            daemon.watch(&w);
        };
        configured(r#"{"ignore_dirs": ["build", "Sub2/x"]}"#);
        assert!(mark().is_ok(), "ignore_dirs beside the tree");
        configured(r#"{"ignore_dirs": ["build", "sub/out"]}"#);
        let why = format!("watchman's ignore_dirs hide part of {}", root.display());
        assert_eq!(mark(), Err(why));
    }

    /// A hung daemon (stopped in place) costs a search at most
    /// [`ASK_WAIT`], and gives no token.
    #[test]
    fn a_search_never_waits_long_for_watchman() {
        let Some(daemon) = live() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical(tmp.path());
        let old = at(&daemon).mark(&root).expect("a token");
        daemon.hang();
        let start = Instant::now();
        let w = Watchman::at(daemon.sock.clone(), ASK_WAIT);
        let got = w.warm(&old, &root, None).map(drop);
        let took = start.elapsed();
        daemon.resume();
        assert!(took < ASK_WAIT + SLACK, "took {took:?}");
        assert_eq!(got, Err("watchman did not answer within 100 ms".into()));
        assert!(w.late());
    }

    /// The token question was late, so no new token came: a search saves
    /// none and checks every file; a server keeps the record's, to ask
    /// since it at the next query.
    #[test]
    fn a_late_answer_gives_no_new_token() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let sock = fake(tmp.path()).sock().to_owned();
        let (root, idx) = (Path::new("/w/sub"), index("/i", 1));
        save(root, &idx, faked(&sock), vec!["b.c".into()], 64, false).unwrap();
        let mut found = Vec::new();
        let asked = ask(root, &idx, 1000, false, &mut found);
        assert_eq!(asked.token, None, "nothing to save");
        assert!(asked.paths.is_none(), "every file is checked");
        let served = ask(root, &idx, 1000, true, &mut Vec::new());
        assert_eq!(served.token, Some(faked(&sock)), "the record's token stays");
        let late = "watchman cannot say what changed (watchman did not answer within 100 ms); \
                    checked every file";
        assert_eq!(found, [Diagnostic::Check(late.into())]);
    }

    /// A poisoned daemon cannot answer: the search asks it once, does not
    /// find it again to take a token, and a server refuses on it.
    #[test]
    fn a_poisoned_daemon_is_asked_once() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let fake = Fake::start(
            tmp.path(),
            |_| json!({"error": "A non-recoverable condition has triggered.  Watchman needs your help!"}),
        );
        let sock = fake.sock().to_owned();
        let (root, idx) = (Path::new("/w/sub"), index("/i", 1));
        save(root, &idx, faked(&sock), vec!["b.c".into()], 64, false).unwrap();
        for served in [true, false] {
            let mut found = Vec::new();
            let asked = ask(root, &idx, 1000, served, &mut found);
            assert_eq!(asked.token, None, "served {served}");
            let said = "this watchman daemon is poisoned: it hit a non-recoverable condition; run \
                        `watchman shutdown-server` once the cause is fixed";
            match served {
                true => assert_eq!(asked.lasting.as_deref(), Some(said)),
                false => assert_eq!(found, [Diagnostic::Check(cannot(said))]),
            }
            assert_eq!(fake.sent(), ["clock"], "served {served}: no token is taken");
        }
    }

    #[test]
    fn warm_restart_then_mark_poisoned_fails_as_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let fake = Fake::start(tmp.path(), |cmd| match cmd[0].as_str().unwrap() {
            "clock" => json!({"clock": "c:1:10"}),
            "query" => json!({"is_fresh_instance": true, "clock": "c:1:11", "files": []}),
            "watch-list" => {
                json!({"error": "A non-recoverable condition has triggered.  Watchman needs your help!"})
            }
            other => panic!("unexpected {other}"),
        });
        let sock = fake.sock().to_owned();
        let (root, idx) = (Path::new("/w/sub"), index("/i", 1));
        save(root, &idx, faked(&sock), vec!["b.c".into()], 64, false).unwrap();
        let said = "this watchman daemon is poisoned: it hit a non-recoverable condition; run \
                    `watchman shutdown-server` once the cause is fixed";
        for served in [true, false] {
            let mut found = Vec::new();
            let asked = ask(root, &idx, 1000, served, &mut found);
            assert_eq!(asked.token, None, "served {served}");
            match served {
                true => assert_eq!(asked.lasting.as_deref(), Some(said)),
                false => assert_eq!(found, [Diagnostic::Check(cannot(said))]),
            }
            assert_eq!(fake.sent(), ["clock", "query", "watch-list"]);
        }
        let res = again(root, Some(&faked(&sock)));
        assert_eq!(res.token, None);
        assert!(res.keep);
        assert_eq!(res.why, Some(cannot(said)));
        assert_eq!(fake.sent(), ["clock", "query", "watch-list"]);
    }

    #[test]
    fn warm_restart_then_mark_late_reports_marks_error() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let ticks = std::sync::atomic::AtomicUsize::new(10);
        let fake = Fake::start(tmp.path(), move |cmd| match cmd[0].as_str().unwrap() {
            "clock" if cmd[2]["sync_timeout"].as_u64().is_some_and(|ms| ms > 0) => {
                json!({"error": "synchronization failed: syncToNow: timed out waiting for cookie file to be observed by watcher: Timer expired."})
            }
            "clock" => json!({"clock": format!("c:1:{}", ticks.fetch_add(1, Ordering::Relaxed))}),
            "query" => json!({"is_fresh_instance": true, "clock": "c:1:99", "files": []}),
            "watch-list" => json!({"roots": ["/w"]}),
            "get-config" => json!({"config": {}}),
            other => panic!("unexpected {other}"),
        });
        let sock = fake.sock().to_owned();
        let (root, idx) = (Path::new("/w/sub"), index("/i", 1));
        save(root, &idx, faked(&sock), vec!["b.c".into()], 64, false).unwrap();
        let late = "watchman did not answer within 100 ms";
        for served in [true, false] {
            let mut found = Vec::new();
            let asked = ask(root, &idx, 1000, served, &mut found);
            assert_eq!(asked.lasting, None, "served {served}");
            match served {
                true => assert_eq!(asked.why, Some(cannot(late))),
                false => assert_eq!(found, [Diagnostic::Check(cannot(late))]),
            }
            assert_eq!(
                fake.sent(),
                [
                    "clock",
                    "query",
                    "watch-list",
                    "get-config",
                    "clock",
                    "clock"
                ]
            );
        }
        let res = again(root, Some(&faked(&sock)));
        assert_eq!(res.why, Some(cannot(late)));
        assert_eq!(
            fake.sent(),
            [
                "clock",
                "query",
                "watch-list",
                "get-config",
                "clock",
                "clock"
            ]
        );
    }

    /// A daemon that answers the token question late is not found again to
    /// take a token: that would wait as long once more.
    #[test]
    fn a_late_warm_question_is_asked_once() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let fake = Fake::start(tmp.path(), |cmd| {
            let synced = cmd[2]["sync_timeout"].as_u64().is_some_and(|ms| ms > 0);
            match cmd[0].as_str().unwrap() {
                "clock" if !synced => json!({"clock": "c:1:10"}),
                "clock" | "query" => {
                    std::thread::sleep(Duration::from_millis(900));
                    json!({"is_fresh_instance": false, "clock": "c:1:11", "files": []})
                }
                "watch-list" => json!({"roots": ["/w"]}),
                "get-config" => json!({"config": {}}),
                other => panic!("unexpected {other}"),
            }
        });
        let sock = fake.sock().to_owned();
        crate::tests::WATCHMAN.set(Some(sock.clone()));
        let (root, of) = (Path::new("/w/sub"), Of::commit("abc"));
        remember(root, &of, faked(&sock), vec![], Inputs::default(), false).unwrap();
        let got = remembered(root, &of);
        let late = "watchman did not answer within 500 ms";
        assert!(matches!(&got, Remembered::Cannot(why) if why == late));
        assert_eq!(fake.sent(), ["clock", "query"]);
        assert_eq!(fake.accepts(), 1);
    }

    /// Against a real daemon: files written while searches go on are each
    /// listed by some search. Each search asks since the last token and
    /// takes the next in the same question, so a change that races with it
    /// falls in the question of this search or in the next.
    #[test]
    fn no_change_falls_between_two_tokens() {
        let Some(daemon) = live() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let (watch, root) = (canonical(tmp.path()), canonical(tmp.path()).join("sub"));
        std::fs::create_dir(&root).unwrap();
        daemon.watch(&watch);
        let mut last = at(&daemon).mark(&root).unwrap();
        let written = 60;
        let done = std::sync::atomic::AtomicBool::new(false);
        let mut listed = std::collections::BTreeSet::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..written {
                    put(&root, &format!("f{i}.c"));
                    std::thread::sleep(Duration::from_millis(5));
                }
                done.store(true, Ordering::Release);
            });
            // Searches go on until two have started after the last write.
            let mut after = 0;
            while after < 2 {
                after += usize::from(done.load(Ordering::Acquire));
                let w = at(&daemon);
                let (next, files) = w.warm(&last, &root, None).unwrap();
                listed.extend(files);
                last = next;
            }
        });
        let missed: Vec<String> = (0..written)
            .map(|i| format!("f{i}.c"))
            .filter(|name| !listed.contains(name))
            .collect();
        assert!(missed.is_empty(), "no search listed {missed:?}");
    }

    #[test]
    fn a_token_is_a_clock_ticked_past_the_first() {
        for (a, b, later) in [
            ("c:1731333968:123:1:41", "c:1731333968:123:1:42", true),
            ("c:1731333968:123:1:42", "c:1731333968:123:1:42", false),
            ("c:1731333968:123:1:42", "c:1731333968:123:1:41", false),
            ("c:1731333968:123:1:41", "c:1731333968:123:2:42", false),
            ("c:1731333968:123:1:41", "c:1731339999:456:1:42", false),
            ("c:1:x", "c:1:2", false),
            ("n:foo", "c:1:2", false),
        ] {
            assert_eq!(ticked(a, b), later, "{a} {b}");
        }
    }

    #[test]
    fn watchman_live_round_trip() {
        let Some(daemon) = live() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = canonical(tmp.path());
        let token = at(&daemon).mark(&root).expect("a token of the tree");
        std::fs::write(root.join("new.c"), b"new").unwrap();
        let reported = |token: &Token| at(&daemon).warm(token, &root, None).unwrap().1;
        assert!(reported(&token).iter().any(|p| p == "new.c"));
        for i in 0..10 {
            let token = at(&daemon).mark(&root).unwrap();
            let name = format!("r{i}.c");
            std::fs::write(root.join(&name), b"raced").unwrap();
            assert!(reported(&token).contains(&name), "rep {i}");
        }
    }

    #[test]
    fn ignore_files_lists_ignored_and_hidden_files_only() {
        let Some(daemon) = live() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let watch = canonical(tmp.path());
        let root = watch.join("sub");
        for rel in [
            "other/.gitignore",
            "sub/.gitignore",
            "sub/dir/.ignore",
            "sub/out/.rgignore",
            "sub/out/.hidden/.gitignore",
            "sub/.git/info/exclude",
            "sub/.git/.gitignore",
            "sub/nested/.git/.gitignore",
        ] {
            put(&watch, rel);
        }
        daemon.watch(&watch);
        let token = at(&daemon).mark(&root).unwrap();
        let mut got = ignore_files(&root, &token).unwrap();
        got.sort();
        assert_eq!(
            got,
            [
                ".gitignore",
                "dir/.ignore",
                "out/.hidden/.gitignore",
                "out/.rgignore"
            ]
        );
        assert_eq!(ignore_files(&watch, &token), None);
    }

    #[test]
    fn remembered_prunes_watchman_query_from_inputs_and_keeps_local_unpruned() {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::CACHE.set(Some(tmp.path().join("cache")));
        let ticks = std::sync::atomic::AtomicUsize::new(10);
        let fake = Fake::start(tmp.path(), move |cmd| match cmd[0].as_str().unwrap() {
            "clock" => json!({"clock": format!("c:1:{}", ticks.fetch_add(1, Ordering::Relaxed))}),
            "query" => json!({"is_fresh_instance": false, "clock": "c:1:99", "files": []}),
            other => panic!("unexpected {other}"),
        });
        let sock = fake.sock().to_owned();
        let (root, of) = (Path::new("/w/sub"), Of::commit("abc"));
        let pruned = Inputs {
            prune: Some(vec!["**/out/**".into()]),
            ..Inputs::default()
        };
        remember(root, &of, faked(&sock), vec![], pruned, false).unwrap();
        assert!(matches!(remembered(root, &of), Remembered::Since { .. }));
        let cmds = fake.commands();
        let q = &cmds[1][2];
        assert_eq!(q["case_sensitive"], true);
        assert_eq!(
            q["expression"],
            json!([
                "not",
                fmgrep_watchman::prune::exclude(&["**/out/**".into()]).unwrap()
            ])
        );
        // Empty prune terms, local `--index` ask(), and files-layout again() keep unpruned queries.
        remember(root, &of, faked(&sock), vec![], Inputs::default(), false).unwrap();
        assert!(matches!(remembered(root, &of), Remembered::Since { .. }));
        let idx = index("/i", 1);
        save(root, &idx, faked(&sock), vec![], 64, false).unwrap();
        assert!(
            ask(root, &idx, 1000, false, &mut Vec::new())
                .paths
                .is_some()
        );
        assert!(again(root, Some(&faked(&sock))).paths.is_some());
        let cmds = fake.commands();
        for cmd_idx in [3, 5, 7] {
            assert!(cmds[cmd_idx][2].get("expression").is_none());
            assert!(cmds[cmd_idx][2].get("case_sensitive").is_none());
        }
    }
}
