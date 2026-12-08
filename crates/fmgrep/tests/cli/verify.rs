//! `fmgrep status --verify`: the data checks that opening an index leaves
//! out, and what a search does with data that fails them.

use std::path::Path;

use crate::{do_index, query_argv, run, stage, stderr};

/// The first level starts right after the header of a docfm blob.
const HEADER_BYTES: usize = 2368;

/// Flip the low bit of the first count of the first level of the first
/// shard: the header and bounds stay valid, the counts do not.
fn damage(index: &Path) {
    let path = index.join("blobs.shard");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER_BYTES + 4] ^= 1;
    std::fs::write(&path, bytes).unwrap();
}

fn status(index: &Path, extra: &[&str]) -> std::process::Output {
    let mut argv = vec!["status".to_string()];
    argv.extend(extra.iter().map(|s| s.to_string()));
    argv.push(index.display().to_string());
    run(&argv)
}

#[test]
fn verify_passes_a_good_index_and_stops_a_damaged_one_in_both_layouts() {
    for store_docs in [false, true] {
        let (_tmp, docs) = stage();
        let index = do_index(&docs, store_docs);
        let good = status(&index, &["--verify"]);
        assert!(good.status.success(), "{store_docs}: {}", stderr(&good));

        damage(&index);
        let bad = status(&index, &["--verify"]);
        let err = stderr(&bad);
        assert_eq!(bad.status.code(), Some(2), "{store_docs}: {err}");
        assert!(
            err.starts_with("error: shard-") && err.contains(".bin: corrupt docfm blob"),
            "{store_docs}: {err}"
        );
        assert!(!err.contains("panicked"), "{err}");

        // Opening reads no data: status without the flag, and a search,
        // still run; the search may count wrong but must not crash.
        let plain = status(&index, &[]);
        assert!(plain.status.success(), "{store_docs}: {}", stderr(&plain));
        let found = run(&query_argv(&index, true, &["printk"]));
        assert_ne!(found.status.code(), Some(101), "{}", stderr(&found));
    }
}

/// The index of six files that two tests below damage.
fn six_files() -> (tempfile::TempDir, std::path::PathBuf) {
    let texts: Vec<String> = (1..=6)
        .map(|i| format!("printk line {i}\nother printk\n"))
        .collect();
    let names: Vec<String> = (1..=6).map(|i| format!("f{i}.c")).collect();
    let files: Vec<(&str, &[u8])> = (0..6)
        .map(|i| (names[i].as_str(), texts[i].as_bytes()))
        .collect();
    let (tmp, docs) = crate::stage_files(&files);
    let index = do_index(&docs, true);
    (tmp, index)
}

/// An index with a damaged count opens and searches: the open reads no
/// data, so it finds its matches. (An open that read the counts refused it:
/// the damaged count made it exit 2.) `status --verify` finds the damage.
#[test]
fn an_index_with_a_damaged_count_opens_and_searches() {
    let (_tmp, index) = six_files();
    let path = index.join("blobs.shard");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER_BYTES + 4] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    let found = run(&query_argv(&index, true, &["printk"]));
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    let bad = status(&index, &["--verify"]);
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
}

/// A byte of the shard of the index of six files below, flipped (xor 0x5a),
/// leaves a blob that opens as before but fails docfm's locate: found by
/// trying each byte. A change of the blob's layout moves it.
const LOCATE_FLIP: usize = 2712;

/// A damaged index that fails a locate is an error line and exit 2, with no
/// `panicked at` line, in a search and in a server.
#[test]
fn a_locate_that_finds_a_damaged_index_prints_only_the_error() {
    use std::io::Write;
    use std::process::Stdio;
    let (_tmp, index) = six_files();
    let path = index.join("blobs.shard");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[LOCATE_FLIP] ^= 0x5a;
    std::fs::write(&path, bytes).unwrap();

    let found = run(&query_argv(&index, true, &["printk"]));
    let err = stderr(&found);
    assert_eq!(found.status.code(), Some(2), "{err}");
    assert!(
        err.starts_with("error: shard-") && err.contains(".bin: corrupt docfm blob: "),
        "{err}"
    );
    assert_eq!(
        (err.lines().count(), err.contains("panicked")),
        (1, false),
        "{err}"
    );

    let request =
        r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["printk"],"mode":"lines"}}"#;
    let mut server = crate::fmgrep()
        .args(["serve", "--stdio", "--no-watch"])
        .arg(&index)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
    let served = server.wait_with_output().unwrap();
    assert!(!stderr(&served).contains("panicked"), "{}", stderr(&served));
    let reply = String::from_utf8_lossy(&served.stdout);
    assert!(reply.contains("corrupt docfm blob: "), "{reply}");
}

/// `status --verify` keeps the note of `status`, that a local index is used
/// and not the server of `FMGREP_SERVER`.
#[test]
fn verify_says_which_server_it_does_not_use() {
    let (_tmp, docs) = stage();
    let index = do_index(&docs, false);
    let with_server = |extra: &[&str]| {
        let mut cmd = crate::fmgrep();
        cmd.arg("status").args(extra).arg(&index);
        cmd.env("FMGREP_SERVER", "127.0.0.1:1").output().unwrap()
    };
    let plain = with_server(&[]);
    let said = String::from_utf8_lossy(&plain.stdout).into_owned();
    assert!(said.contains("(FMGREP_SERVER)"), "{said}");
    let verified = with_server(&["--verify"]);
    let said = String::from_utf8_lossy(&verified.stdout).into_owned();
    assert!(verified.status.success(), "{}", stderr(&verified));
    assert!(
        said.contains("not the server at 127.0.0.1:1 (FMGREP_SERVER)"),
        "{said}"
    );
}

#[test]
fn verify_refuses_a_server() {
    let out = run(&["status", "--verify", "--server", "127.0.0.1:1"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    // The flag exists and conflicts: clap exits 2 for an unknown flag too.
    assert!(
        stderr(&out).contains("cannot be used with"),
        "{}",
        stderr(&out)
    );
}
