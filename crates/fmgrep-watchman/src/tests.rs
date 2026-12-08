use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;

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

/// A daemon on a socket in `dir` that watches `/w` and answers as
/// `mode` says.
fn fake(dir: &Path, mode: Arc<AtomicU8>) -> PathBuf {
    let sock = dir.join("sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let mut syncs = 0;
        for (tick, conn) in listener.incoming().enumerate() {
            let mut conn = conn.unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            let cmd: serde_json::Value = serde_json::from_str(&line).unwrap();
            let mode = mode.load(Ordering::Relaxed);
            if cmd[0] == "watch-list" {
                syncs = 0;
            }
            let synced = cmd[2]["sync_timeout"].as_u64().is_some_and(|ms| ms > 0);
            syncs += usize::from(synced);
            let reply = match (cmd[0].as_str().unwrap(), mode) {
                (_, ONE_SYNC) if syncs > 1 => json!({"error": "synced twice"}),
                ("query", ONE_SYNC) => json!({"is_fresh_instance": false, "files": ["a.c"]}),
                ("watch-list", _) => json!({"roots": ["/w"]}),
                ("get-config", _) => json!({"config": {}}),
                ("clock", CRAWL_CLOCK) if synced => json!({"error": CRAWL_TEXT}),
                ("clock", STUCK) => json!({"clock": "c:1:2"}),
                ("clock", _) => json!({"clock": format!("c:1:{tick}")}),
                ("query", ERROR) => json!({"error": "bad"}),
                ("query", SYNC_FAILED) => json!({"error": "synchronization failed: \
                    syncToNow: timed out waiting for cookie file to be observed by \
                    watcher within 74 milliseconds: Timer expired."}),
                ("query", NO_COOKIE) => json!({"error": "std::system_error: syncToNow: \
                    timed out waiting for cookie file to be observed by watcher within 74 \
                    milliseconds: Connection timed out"}),
                ("query", CRAWL | CRAWL_CLOCK) => json!({"error": CRAWL_TEXT}),
                ("query", _) => json!({"error": "bad"}),
                (other, _) => panic!("unexpected {other}"),
            };
            writeln!(conn, "{}", json!({"unilateral": true, "log": "noise"})).unwrap();
            writeln!(conn, "{reply}").unwrap();
        }
    });
    sock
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
    let sock = fake(tmp.path(), Arc::clone(&mode));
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
    let sock = fake(tmp.path(), Arc::clone(&mode));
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
    let sock = fake(tmp.path(), Arc::new(AtomicU8::new(STUCK)));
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
    let sock = fake(tmp.path(), Arc::new(AtomicU8::new(ONE_SYNC)));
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
