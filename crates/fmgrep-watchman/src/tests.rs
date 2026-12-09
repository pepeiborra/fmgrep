use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::fake::Fake;
use crate::{Token, Watchman, hides};

/// Under load.
const SLACK: Duration = Duration::from_millis(1500);
/// What a load of fmgrep gives a token and its question.
const ASK_WAIT: Duration = Duration::from_millis(100);

/// Replies that a real daemon gives only in states a test cannot make
/// it hold: a query error text, two texts of a sync that timed out (the
/// second came from a real daemon), the error of a sync during a crawl,
/// to a query or to a synced clock as well (a plain one answers), and the clocks of a crawl's tail,
/// which share one tick.
const ERROR: u8 = 0;
const SYNC_FAILED: u8 = 1;
const NO_COOKIE: u8 = 2;
const CRAWL: u8 = 3;
const CRAWL_CLOCK: u8 = 4;
const STUCK: u8 = 5;
/// Answers the query with two files and a newer clock.
const FILES: u8 = 6;
/// Answers the query as a daemon that restarted.
const FRESH: u8 = 7;
/// Answers the clock as a daemon that does not watch the tree.
const GONE: u8 = 8;

const CRAWL_TEXT: &str = "synchronization failed: syncToNow: timed out waiting for cookie \
    file to be observed by watcher within 74 milliseconds: Timer expired. \
    (performing initial crawl)";

/// A daemon on a socket in `dir` that watches `/w` and answers as `mode`
/// says.
fn daemon(dir: &Path, mode: Arc<AtomicU8>) -> Fake {
    let ticks = AtomicUsize::new(0);
    Fake::start(dir, move |cmd| {
        let mode = mode.load(Ordering::Relaxed);
        let tick = ticks.fetch_add(1, Ordering::Relaxed);
        let synced = cmd[2]["sync_timeout"].as_u64().is_some_and(|ms| ms > 0);
        match (cmd[0].as_str().unwrap(), mode) {
            ("watch-list", _) => json!({"roots": ["/w"]}),
            ("get-config", _) => json!({"config": {}}),
            ("clock", CRAWL_CLOCK) if synced => json!({"error": CRAWL_TEXT}),
            ("clock", GONE) => {
                json!({"error": "unable to resolve root /w/sub: directory /w/sub is not watched"})
            }
            ("clock", STUCK) => json!({"clock": "c:1:2"}),
            ("clock", _) => json!({"clock": format!("c:1:{tick}")}),
            ("query", FILES) => {
                json!({"is_fresh_instance": false, "clock": format!("c:1:{tick}"),
                       "files": ["a.c", "d/x.c"]})
            }
            ("query", FRESH) => json!({"is_fresh_instance": true, "clock": "c:1:9", "files": []}),
            ("query", STUCK) => json!({"is_fresh_instance": false, "clock": "c:1:2", "files": []}),
            ("query", ERROR) => json!({"error": "bad"}),
            ("query", SYNC_FAILED) => json!({"error": "synchronization failed: \
                syncToNow: timed out waiting for cookie file to be observed by \
                watcher within 74 milliseconds: Timer expired."}),
            ("query", NO_COOKIE) => json!({"error": "std::system_error: syncToNow: \
                timed out waiting for cookie file to be observed by watcher within 74 \
                milliseconds: Connection timed out"}),
            ("query", CRAWL | CRAWL_CLOCK) => json!({"error": CRAWL_TEXT}),
            (other, _) => panic!("unexpected {other}"),
        }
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

/// An error text, and the texts of a sync that timed out, which mean
/// it did not answer in time, so the record is kept.
#[test]
fn an_error_text_is_the_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicU8::new(ERROR));
    let fake = daemon(tmp.path(), Arc::clone(&mode));
    let sock = fake.sock().to_owned();
    let root = Path::new("/w/sub");
    for (m, want, late) in [
        (ERROR, "watchman: bad", false),
        (SYNC_FAILED, "watchman did not answer within 5000 ms", true),
        (NO_COOKIE, "watchman did not answer within 5000 ms", true),
        (CRAWL, "watchman is still crawling /w/sub", true),
    ] {
        mode.store(m, Ordering::Relaxed);
        let w = Watchman::at(sock.clone(), Duration::from_secs(5));
        assert_eq!(
            w.warm(&faked(&sock), root, None).map(drop),
            Err(want.into()),
            "mode {m}"
        );
        assert_eq!(w.late(), late, "mode {m}");
    }
}

#[test]
fn ignore_dirs_hide_at_under_or_above_the_tree() {
    for (dirs, relative, hidden) in [
        (json!([]), "", false),
        (json!(["build"]), "", true),
        (json!(["build"]), "sub", false),
        (json!(["subway", "a/sub"]), "sub", false),
        (json!(["sub"]), "sub", true),
        (json!(["sub/out/"]), "sub", true),
        (json!(["a"]), "a/b", true),
        (json!(["A/B/c"]), "a/b", true),
        (json!(["./sub"]), "x", true),
        (json!(["../x"]), "x", true),
        (json!([1]), "x", true),
        (json!("build"), "x", true),
    ] {
        assert_eq!(hides(&dirs, relative), hidden, "{dirs} {relative}");
    }
}

/// Late or crawling, as watchman's error texts say, to the token
/// question or to the clocks.
#[test]
fn a_search_says_why_watchman_was_late() {
    let tmp = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicU8::new(SYNC_FAILED));
    let fake = daemon(tmp.path(), Arc::clone(&mode));
    let sock = fake.sock().to_owned();
    let root = Path::new("/w/sub");
    for (m, want) in [
        (SYNC_FAILED, "watchman did not answer within 100 ms"),
        (CRAWL, "watchman is still crawling /w/sub"),
        (CRAWL_CLOCK, "watchman is still crawling /w/sub"),
    ] {
        mode.store(m, Ordering::Relaxed);
        let w = Watchman::at(sock.clone(), ASK_WAIT);
        let got = w.warm(&faked(&sock), root, None).map(drop);
        assert_eq!(got, Err(want.into()), "mode {m}");
        assert!(w.late(), "mode {m}");
    }
}

/// A crawl's tail answers syncs at once, all with the crawl's tick, which
/// changes made then get too: no token.
#[test]
fn a_clock_from_a_crawls_tail_is_no_token() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = daemon(tmp.path(), Arc::new(AtomicU8::new(STUCK)));
    let sock = fake.sock().to_owned();
    let w = Watchman::at(sock, Duration::from_secs(5));
    assert_eq!(
        w.mark(Path::new("/w/sub")),
        Err("watchman is still crawling /w/sub".into())
    );
    assert!(w.late());
}

/// A token question is a clock and a synced query on one connection; the
/// answer's clock is the new token, and `exclude` is a `not` expression.
#[test]
fn a_warm_question_is_a_clock_and_a_query() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = daemon(tmp.path(), Arc::new(AtomicU8::new(FILES)));
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let old = faked(fake.sock());
    let skip = json!(["dirname", "out"]);
    let (token, files) = w.warm(&old, Path::new("/w/sub"), Some(&skip)).unwrap();
    assert_eq!(files, ["a.c", "d/x.c"]);
    assert_eq!(
        (
            token.clock.as_str(),
            token.watch.as_str(),
            token.sock.as_str()
        ),
        ("c:1:1", "/w", old.sock.as_str())
    );
    assert_eq!(fake.sent(), ["clock", "query"]);
    assert_eq!(fake.accepts(), 1);
    let query = &fake.commands()[1];
    assert_eq!(query[1], "/w");
    assert_eq!(query[2]["since"], "c:1:1");
    assert_eq!(query[2]["relative_root"], "sub");
    assert_eq!(query[2]["case_sensitive"], true);
    assert_eq!(query[2]["expression"], json!(["not", ["dirname", "out"]]));
    assert!(query[2]["sync_timeout"].as_u64().unwrap() > 0);
    let (again, _) = w.warm(&old, Path::new("/w/sub"), None).unwrap();
    assert_eq!(again.clock, "c:1:3", "the new token, not the old one");
    assert!(fake.commands()[3][2].get("expression").is_none());
    assert!(fake.commands()[3][2].get("case_sensitive").is_none());
}

/// A restart, the watch added again or deleted files pruned: no list.
#[test]
fn a_fresh_instance_gives_no_list() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = daemon(tmp.path(), Arc::new(AtomicU8::new(FRESH)));
    let root = Path::new("/w/sub");
    for (served, last) in [
        (false, "the last search"),
        (true, "the server last asked it"),
    ] {
        let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5)).served(served);
        let why = w.warm(&faked(fake.sock()), root, None).unwrap_err();
        assert_eq!(
            why,
            format!(
                "watchman restarted, added the watch again or pruned deleted files since {last}"
            )
        );
        assert!(!w.late());
    }
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let other = tempfile::tempdir().unwrap();
    let gone = daemon(other.path(), Arc::new(AtomicU8::new(GONE)));
    let at_gone = Watchman::at(gone.sock().to_owned(), Duration::from_secs(5));
    let why = at_gone.warm(&faked(gone.sock()), root, None).unwrap_err();
    assert!(
        why.starts_with("watchman restarted"),
        "a gone watch is one: {why}"
    );
    assert_eq!(gone.sent(), ["clock"]);
    let beside = Token {
        watch: "/x".into(),
        ..faked(fake.sock())
    };
    assert_eq!(
        w.warm(&beside, root, None).unwrap_err(),
        "the token watches another root"
    );
}

/// A query answered with the tick of the clock before it came in a crawl's
/// tail: no token.
#[test]
fn a_warm_answer_from_a_crawls_tail_is_no_token() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = daemon(tmp.path(), Arc::new(AtomicU8::new(STUCK)));
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let why = w
        .warm(&faked(fake.sock()), Path::new("/w/sub"), None)
        .unwrap_err();
    assert_eq!(why, "watchman is still crawling /w/sub");
    assert!(w.late());
}

#[test]
fn watchman_gives_up_on_a_socket_that_never_accepts() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("sock");
    let _listener = UnixListener::bind(&sock).unwrap();
    let start = Instant::now();
    let w = Watchman::at(sock, Duration::from_secs(1));
    let why = w.mark(Path::new("/w/sub")).unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(1) + SLACK);
    assert_eq!(why, "watchman did not answer within 1000 ms");
    assert!(w.late());
}

#[test]
fn watchman_detection_kills_a_stalled_child() {
    use std::os::unix::fs::PermissionsExt as _;
    const BUDGET: Duration = Duration::from_secs(1);
    let tmp = tempfile::tempdir().unwrap();
    let script = |name: &str, body: &str| {
        let path = tmp.path().join(name);
        let body = format!("#!/bin/sh\n[ -n \"$PROBE\" ] && exit 0\n{body}\n");
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A thread forking meanwhile may hold the file open for writing
        // until its child execs: wait until it runs.
        let probe = || std::process::Command::new(&path).env("PROBE", "1").status();
        while probe().is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        path
    };
    // The child sleeps 30 s: a detect that does not kill it at its
    // budget waits that long. Any bound well under 30 s shows the kill.
    let start = Instant::now();
    let stalled = Watchman::detect(&script("stalls", "exec sleep 30"), BUDGET);
    assert!(start.elapsed() < BUDGET * 10, "took {:?}", start.elapsed());
    assert_eq!(
        stalled,
        Err("watchman get-sockname did not answer within 1000 ms".into())
    );
    let args = tmp.path().join("args");
    let answers = script(
        "answers",
        &format!(
            r#"echo "$@" > {}; echo '{{"sockname": "/s"}}'"#,
            args.display()
        ),
    );
    assert_eq!(Watchman::detect(&answers, BUDGET * 5), Ok("/s".into()));
    let args = std::fs::read_to_string(&args).unwrap();
    assert_eq!(args, "--no-pretty get-sockname\n", "may start the daemon");
    // A daemon started by the client may keep its stdout open, here for
    // 30 s: a detect that waited for the end of stdout would reach its
    // budget and fail.
    let holds = script("holds", r#"echo '{"sockname": "/s"}'; sleep 30 &"#);
    let start = Instant::now();
    assert_eq!(Watchman::detect(&holds, BUDGET * 5), Ok("/s".into()));
    assert!(start.elapsed() < BUDGET * 5, "took {:?}", start.elapsed());
    let failed = Watchman::detect(&script("fails", "exit 1"), BUDGET).unwrap_err();
    assert!(
        failed.starts_with("watchman get-sockname failed (exit status: 1"),
        "{failed}"
    );
    let missing = Watchman::detect(&tmp.path().join("none"), BUDGET).unwrap_err();
    assert!(
        missing.starts_with("cannot run watchman (") && missing.ends_with("; install watchman"),
        "{missing}"
    );
}

/// A search's calls share one connection: the five commands of `mark` on a
/// tree no watch covers, noise between the replies, one accept.
#[test]
fn a_search_uses_one_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let watched = AtomicU8::new(0);
    let fake = Fake::start(tmp.path(), move |cmd| match cmd[0].as_str().unwrap() {
        "watch-list" => json!({"roots": []}),
        "watch-project" => json!({"watch": "/w", "relative_path": "sub"}),
        "get-config" => json!({"config": {}}),
        "clock" => json!({"clock": format!("c:1:{}", watched.fetch_add(1, Ordering::Relaxed))}),
        other => panic!("unexpected {other}"),
    });
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let token = w.mark(Path::new("/w/sub")).unwrap();
    assert_eq!(
        (token.watch.as_str(), token.relative.as_str()),
        ("/w", "sub")
    );
    let asked = [
        "watch-list",
        "watch-project",
        "get-config",
        "clock",
        "clock",
    ];
    assert_eq!(fake.sent(), asked);
    assert_eq!(fake.accepts(), 1);
}

/// A daemon that takes one connection at a time, and runs `serve` on it.
fn listen(dir: &Path, serve: impl Fn(usize, UnixStream) + Send + 'static) -> PathBuf {
    let sock = dir.join("sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for (n, conn) in listener.incoming().flatten().enumerate() {
            serve(n, conn);
        }
    });
    sock
}

fn line_of(conn: &UnixStream) -> Option<String> {
    let mut line = String::new();
    let n = BufReader::new(conn).read_line(&mut line).ok()?;
    (n > 0).then_some(line)
}

/// A reply that arrives in pieces, after noise, is one reply.
#[test]
fn a_reply_in_chunks_after_noise_is_one_reply() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = listen(tmp.path(), |_, mut conn| {
        let _ = line_of(&conn);
        let noise = json!({"unilateral": true, "subscription": "s"});
        let log = json!({"log": "something"});
        let reply = json!({"roots": ["/w"]}).to_string();
        let (a, b) = reply.split_at(5);
        for part in [format!("{noise}\n{log}\n{a}"), format!("{b}\n")] {
            conn.write_all(part.as_bytes()).unwrap();
            conn.flush().unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let w = Watchman::at(sock, Duration::from_secs(5));
    assert_eq!(
        w.watch(Path::new("/w/sub")),
        Ok(("/w".into(), "sub".into()))
    );
}

/// A daemon that closed the connection since the last call (it restarted,
/// or dropped an idle client) costs one new connection, not an error.
#[test]
fn a_connection_the_daemon_closed_is_opened_again_once() {
    let tmp = tempfile::tempdir().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepts);
    let sock = listen(tmp.path(), move |n, mut conn| {
        counted.store(n + 1, Ordering::Relaxed);
        while line_of(&conn).is_some() {
            writeln!(conn, "{}", json!({"roots": ["/w"]})).unwrap();
            if n == 0 {
                return;
            }
        }
    });
    let w = Watchman::at(sock, Duration::from_secs(5));
    let root = Path::new("/w/sub");
    assert!(w.watch(root).is_ok());
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    assert!(w.watch(root).is_ok(), "the second call reconnects");
    assert!(w.watch(root).is_ok());
    assert_eq!(accepts.load(Ordering::Relaxed), 2);
}

/// A connection opened for a call that the daemon closes without a reply
/// fails that call: only a connection kept from an earlier call is opened
/// again.
#[test]
fn a_daemon_that_always_hangs_up_fails_the_call() {
    let tmp = tempfile::tempdir().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepts);
    let sock = listen(tmp.path(), move |_, conn| {
        counted.fetch_add(1, Ordering::Relaxed);
        let _ = line_of(&conn);
    });
    let w = Watchman::at(sock, Duration::from_secs(5));
    assert_eq!(w.watch(Path::new("/w")), Err("watchman: no reply".into()));
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    assert!(!w.late());
}

/// A reply past 64 MiB is refused, not read to its end.
#[test]
fn a_reply_over_64_mib_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = listen(tmp.path(), |_, mut conn| {
        let _ = line_of(&conn);
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..66 {
            if conn.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    let w = Watchman::at(sock, Duration::from_secs(20));
    let why = w.watch(Path::new("/w")).unwrap_err();
    assert_eq!(why, "watchman: a reply larger than 64 MiB");
}

/// No socket: the answer is at once, whatever the budget.
#[test]
fn a_missing_socket_fails_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let w = Watchman::at(tmp.path().join("none"), Duration::from_secs(5));
    let why = w.mark(Path::new("/w/sub")).unwrap_err();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(why.starts_with("no watchman daemon answers on "), "{why}");
    assert!(!w.late());
}

/// A poisoned daemon is asked once: its reason, with what to do, is every
/// later call's, and `fatal` says so.
#[test]
fn a_poisoned_daemon_is_asked_once() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = Fake::start(tmp.path(), |_| {
        json!({"error": "A non-recoverable condition has triggered.  Watchman needs your help!\n\
                         The triggering condition was at timestamp=1700000000: inotify_add_watch(/w) -> Too many open files"})
    });
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let root = Path::new("/w/sub");
    let why = w.mark(root).unwrap_err();
    assert!(why.starts_with("this watchman daemon is poisoned"), "{why}");
    assert!(
        why.ends_with("then run `watchman shutdown-server`"),
        "{why}"
    );
    assert!(w.fatal() && !w.late());
    assert_eq!(fake.sent(), ["watch-list"]);
    assert_eq!(w.mark(root), Err(why.clone()));
    assert_eq!(w.warm(&faked(fake.sock()), root, None).unwrap_err(), why);
    assert!(fake.sent().is_empty(), "nothing is asked after it");
    assert_eq!(fake.accepts(), 1);
}

/// What watchman says is told by its header, not by a word that a path of
/// the error holds: `re-crawling` in a poisoned reply, `non-recoverable
/// condition` in the path of a plain error.
#[test]
fn a_poisoned_reply_is_told_by_its_header_not_by_its_path() {
    let root = Path::new("/w/sub");
    for (error, fatal) in [
        (
            "A non-recoverable condition has triggered.  Watchman needs your help!\n\
             The triggering condition was at timestamp=1700000000: inotify_add_watch(/w/re-crawling/x) -> Too many open files",
            true,
        ),
        (
            "A non-recoverable condition has triggered.  Watchman needs your help!\n\
             The triggering condition was at timestamp=1700000000: /w/dir is not watched/x",
            true,
        ),
        (
            "unable to resolve root /w/non-recoverable condition/c: No such file or directory",
            false,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Fake::start(tmp.path(), move |_| json!({ "error": error }));
        let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
        let why = w.mark(root).unwrap_err();
        assert_eq!((w.fatal(), w.late()), (fatal, false), "{why}");
        assert_eq!(why.contains("shutdown-server"), fatal, "{why}");
    }
}

/// A limit of inotify watches refuses that watch, in watchman's words and
/// with what to do; the daemon is not poisoned.
#[test]
fn an_inotify_limit_refuses_one_watch_not_the_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = Fake::start(tmp.path(), |cmd| match cmd[0].as_str().unwrap() {
        "watch-list" => json!({"roots": []}),
        _ => json!({"error": "inotify_add_watch(/w/sub) -> The user limit on the total number \
                              of inotify watches was reached; increase the \
                              fs.inotify.max_user_watches sysctl"}),
    });
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let why = w.mark(Path::new("/w/sub")).unwrap_err();
    assert!(
        why.ends_with("; raise fs.inotify.max_user_watches"),
        "{why}"
    );
    assert!(!w.fatal() && !w.late());
}

/// With the system's limit of inotify instances in hand, a new watch is not
/// asked for near it, as watchman would be poisoned; one that is covered, or
/// has room, is.
#[test]
fn a_new_watch_is_not_asked_for_near_the_inotify_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let watches =
        |held: usize| -> Vec<String> { (0..held).map(|i| format!("/other/{i}")).collect() };
    let held = Arc::new(AtomicUsize::new(7));
    let counted = Arc::clone(&held);
    let fake = Fake::start(tmp.path(), move |cmd| match cmd[0].as_str().unwrap() {
        "watch-list" => json!({"roots": watches(counted.load(Ordering::Relaxed))}),
        "watch-project" => json!({"watch": "/w/sub", "relative_path": ""}),
        other => panic!("unexpected {other}"),
    });
    let at =
        |max| Watchman::at(fake.sock().to_owned(), Duration::from_secs(5)).inotify_instances(max);
    let root = Path::new("/w/sub");
    let why = at(Some(8)).watch(root).unwrap_err();
    assert!(
        why.starts_with("watchman holds 7 watches (near fs.inotify.max_user_instances=8);"),
        "{why}"
    );
    assert_eq!(fake.sent(), ["watch-list"], "watch-project is not sent");
    assert_eq!(
        at(Some(128)).watch(root),
        Ok(("/w/sub".into(), String::new()))
    );
    assert_eq!(fake.sent(), ["watch-list", "watch-project"]);
    assert!(at(None).watch(root).is_ok(), "no limit known: asked");
}

#[test]
fn ignore_files_queries_outside_git_and_checks_root() {
    let tmp = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicU8::new(FILES));
    let fake = daemon(tmp.path(), Arc::clone(&mode));
    let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
    let tok = faked(fake.sock());
    assert_eq!(w.ignore_files(&tok, Path::new("/w/other")), None);
    assert!(fake.sent().is_empty());
    assert_eq!(
        w.ignore_files(&tok, Path::new("/w/sub")).unwrap(),
        ["a.c", "d/x.c"]
    );
    let q = &fake.commands()[0][2];
    assert_eq!(q["relative_root"], "sub");
    assert_eq!(q["glob_includedotfiles"], true);
    assert_eq!(q["sync_timeout"], 0);
    assert_eq!(q["expression"][0], "not");
    assert_eq!(
        q["glob"],
        json!(["**/.gitignore", "**/.ignore", "**/.rgignore"])
    );
    let root_tok = Token {
        relative: String::new(),
        ..tok
    };
    assert!(w.ignore_files(&root_tok, Path::new("/w")).is_some());
    assert!(fake.commands()[1][2].get("relative_root").is_none());
    mode.store(ERROR, Ordering::Relaxed);
    assert_eq!(w.ignore_files(&root_tok, Path::new("/w")), None);
}
