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
/// Each ask, from its watch-list on, may sync once; a second sync fails.
const ONE_SYNC: u8 = 6;

const CRAWL_TEXT: &str = "synchronization failed: syncToNow: timed out waiting for cookie \
                          file to be observed by watcher within 74 milliseconds: Timer \
                          expired. (performing initial crawl)";

/// A daemon on a socket in `dir` that watches `/w` and answers as `mode`
/// says.
fn daemon(dir: &Path, mode: Arc<AtomicU8>) -> Fake {
    let (ticks, syncs) = (AtomicUsize::new(0), AtomicUsize::new(0));
    Fake::start(dir, move |cmd| {
        let mode = mode.load(Ordering::Relaxed);
        let tick = ticks.fetch_add(1, Ordering::Relaxed);
        if cmd[0] == "watch-list" {
            syncs.store(0, Ordering::Relaxed);
        }
        let synced = cmd[2]["sync_timeout"].as_u64().is_some_and(|ms| ms > 0);
        let syncs = syncs.fetch_add(usize::from(synced), Ordering::Relaxed) + usize::from(synced);
        match (cmd[0].as_str().unwrap(), mode) {
            (_, ONE_SYNC) if syncs > 1 => json!({"error": "synced twice"}),
            ("query", ONE_SYNC) => json!({"is_fresh_instance": false, "files": ["a.c"]}),
            ("watch-list", _) => json!({"roots": ["/w"]}),
            ("get-config", _) => json!({"config": {}}),
            ("clock", CRAWL_CLOCK) if synced => json!({"error": CRAWL_TEXT}),
            ("clock", STUCK) => json!({"clock": "c:1:2"}),
            ("clock", _) => json!({"clock": format!("c:1:{tick}")}),
            ("query", ERROR) => json!({"error": "bad"}),
            ("query", SYNC_FAILED) => json!({"error": "synchronization failed: \\
                syncToNow: timed out waiting for cookie file to be observed by \\
                watcher within 74 milliseconds: Timer expired."}),
            ("query", NO_COOKIE) => json!({"error": "std::system_error: syncToNow: \\
                timed out waiting for cookie file to be observed by watcher within 74 \\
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
        assert_eq!(w.since(&faked(&sock), root), Err(want.into()), "mode {m}");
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
        let got = w.mark(root).and_then(|_| w.since(&faked(&sock), root));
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

/// An ask syncs once: its token's clock does, and the question after it
/// to the same watch does not. A question to another watch syncs.
#[test]
fn an_ask_syncs_once() {
    let tmp = tempfile::tempdir().unwrap();
    let fake = daemon(tmp.path(), Arc::new(AtomicU8::new(ONE_SYNC)));
    let sock = fake.sock().to_owned();
    let root = Path::new("/w/sub");
    let w = Watchman::at(sock.clone(), Duration::from_secs(5));
    w.mark(root).expect("one synced clock");
    assert_eq!(w.since(&faked(&sock), root), Ok(vec!["a.c".to_owned()]));
    let above = Token {
        watch: "/".into(),
        relative: "w/sub".into(),
        ..faked(&sock)
    };
    assert_eq!(w.since(&above, root), Err("watchman: synced twice".into()));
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
