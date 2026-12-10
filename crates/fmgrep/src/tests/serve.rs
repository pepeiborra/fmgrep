//! `serve` / `--server` over both layouts: same answers as a local search.

use std::io::Write;
use std::sync::mpsc;

use super::*;

use crate::cli::dispatch_to;

/// `serve --stdio` over `requests`; one output line per response.
fn serve_stdio(index: &Path, requests: &[&str]) -> Vec<serde_json::Value> {
    let input = requests
        .iter()
        .map(|r| format!("{r}\n"))
        .collect::<String>();
    let mut out = Vec::new();
    let words = argv(&[
        "serve",
        "--stdio",
        "--no-watch",
        &index.display().to_string(),
    ]);
    assert!(matches!(
        dispatch_to(&words, &mut input.as_bytes(), &mut out, false),
        Ok(Outcome::Done)
    ));
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn result_report(response: &serde_json::Value) -> serde_json::Value {
    timeless(serde_json::from_value::<OutputReport>(response["result"].clone()).unwrap())
}

/// A writer that takes `limit` bytes and then fails as a socket does when its
/// peer reads none of the answer for the write timeout.
struct Stalled {
    kept: Vec<u8>,
    limit: usize,
    kind: std::io::ErrorKind,
}

impl Write for Stalled {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let room = self.limit - self.kept.len();
        if room == 0 {
            return Err(self.kind.into());
        }
        let n = room.min(b.len());
        self.kept.extend_from_slice(&b[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An answer cut by a failed write is followed by no response, which
/// would be written into the cut frame; a peer that read none of it for the
/// write timeout is closed as idle, not as a fault.
#[test]
fn a_write_that_fails_mid_answer_ends_the_connection_without_a_response() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let streamed = r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["printk"],"mode":"lines","stream":true,"rendered":true}}"#;
    let plain = r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["printk"],"mode":"lines","rendered":true}}"#;
    let status = r#"{"jsonrpc":"2.0","id":1,"method":"status"}"#;
    let words = argv(&[
        "serve",
        "--stdio",
        "--no-watch",
        &index.display().to_string(),
    ]);
    let idle = "closed a connection that read none of its answer for 5 minutes";
    // The response of a query that is not streamed, and of a `status`, is cut
    // the same way, and is as much an idle close.
    for (query, kind, want) in [
        (streamed, std::io::ErrorKind::WouldBlock, idle),
        (
            streamed,
            std::io::ErrorKind::BrokenPipe,
            "failed to write matches",
        ),
        (plain, std::io::ErrorKind::WouldBlock, idle),
        (
            plain,
            std::io::ErrorKind::BrokenPipe,
            "failed to write response",
        ),
        (status, std::io::ErrorKind::WouldBlock, idle),
        (
            status,
            std::io::ErrorKind::BrokenPipe,
            "failed to write response",
        ),
    ] {
        let mut out = Stalled {
            kept: Vec::new(),
            limit: 10,
            kind,
        };
        let input = format!("{query}\n");
        let err = match dispatch_to(&words, &mut input.as_bytes(), &mut out, false) {
            Err(e) => e,
            Ok(_) => panic!("{kind:?}: the cut answer is an error"),
        };
        assert!(err.contains(want), "{kind:?}: {err}");
        assert_eq!(out.kept.len(), 10, "{kind:?}: no response after the cut");
        if query == streamed {
            assert!(
                !String::from_utf8_lossy(&out.kept).contains("jsonrpc"),
                "{kind:?}"
            );
        }
    }
}

#[test]
fn a_panicking_request_gets_an_error_and_the_server_goes_on() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let index = staged(tmp.path(), store_docs);
        let got = serve_stdio(
            &index,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"panic"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"status"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"query","params":{"terms":["printk"]}}"#,
                r#"{"jsonrpc":"2.0","id":4,"method":"shutdown"}"#,
            ],
        );
        assert_eq!(got.len(), 4, "store_docs={store_docs}: {got:?}");
        assert_eq!(got[0]["id"], 1, "store_docs={store_docs}");
        assert_eq!(got[0]["error"]["code"], -32603, "store_docs={store_docs}");
        assert_eq!(
            got[0]["error"]["message"], "error: internal error: boom",
            "store_docs={store_docs}"
        );
        assert_eq!(got[1]["result"]["files"], 2, "store_docs={store_docs}");
        let want = query(&index, &["-F"], &["printk"]).unwrap();
        assert_eq!(
            result_report(&got[2]),
            timeless(want),
            "store_docs={store_docs}"
        );
    }
}

#[test]
fn serve_stdio_matches_query() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let index = staged(tmp.path(), store_docs);
        let got = serve_stdio(
            &index,
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["printk","aa","pr[i1]ntk",""]}}"#,
                r#"{"jsonrpc":"2.0","id":"two","method":"query","params":{"terms":["pr.ntk"],"regex":true}}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"query","params":{"terms":["PRINTK"],"ignore_case":true}}"#,
                "",
                r#"{"jsonrpc":"2.0","id":4,"method":"status"}"#,
                r#"{"jsonrpc":"2.0","id":5,"method":"shutdown"}"#,
                r#"{"jsonrpc":"2.0","id":6,"method":"status"}"#,
            ],
        );
        assert_eq!(got.len(), 5, "store_docs={store_docs}: {got:?}");
        let want = [
            query(&index, &["-F"], &["printk", "aa", "pr[i1]ntk", ""]).unwrap(),
            query(&index, &[], &["pr.ntk"]).unwrap(),
            query(&index, &["-i"], &["PRINTK"]).unwrap(),
        ];
        for (response, want) in got.iter().zip(want) {
            assert_eq!(response["jsonrpc"], "2.0", "store_docs={store_docs}");
            assert_eq!(
                result_report(response),
                timeless(want),
                "store_docs={store_docs}"
            );
        }
        assert_eq!(got[1]["id"], "two", "store_docs={store_docs}");
        let status = &got[3]["result"];
        assert_eq!(got[3]["id"], 4, "store_docs={store_docs}");
        assert_eq!(status["store_docs"], store_docs, "store_docs={store_docs}");
        assert_eq!(status["files"], 2, "store_docs={store_docs}");
        assert_eq!(status["num_bytes"], 53, "store_docs={store_docs}");
        let mut keys: Vec<&str> = status
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        let mut want = vec![
            "files",
            "format",
            "index_size_bytes",
            "load_us",
            "num_bytes",
            "root",
            "store_docs",
        ];
        // The corpus is in no git checkout: the reason there is no commit.
        if store_docs {
            want.push("why_no_commit");
        }
        assert_eq!(keys, want, "store_docs={store_docs}");
        let why = status.get("why_no_commit").and_then(|w| w.as_str());
        assert_eq!(
            why.is_some_and(|w| w.ends_with(" is in no git checkout")),
            store_docs,
            "store_docs={store_docs}"
        );
        let docs = match store_docs {
            true => index.clone(),
            false => PathBuf::from(read_manifest(&index).unwrap().corpus_root.unwrap()),
        };
        let root = std::fs::canonicalize(docs).unwrap().display().to_string();
        assert_eq!(status["root"], root, "store_docs={store_docs}");
        assert_eq!(
            got[4]["result"]["status"], "shutting down",
            "store_docs={store_docs}"
        );
    }
}

#[test]
fn serve_stdio_ends_at_eof() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let got = serve_stdio(
        &index,
        &[r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["printk"]}}"#],
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["result"]["queries"][0]["total_matches"], 4);
}

/// A lines search reports its matched lines; with `stats`, rg's matches.
#[test]
fn a_lines_report_counts_matched_lines_unless_stats() {
    let request =
        |params: &str| format!(r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{params}}}"#);
    let cases = [
        (r#""terms":["printk"],"mode":"lines""#, (3, 4)),
        (
            r#""terms":["printk"],"mode":"lines","color":"always""#,
            (3, 4),
        ),
        (
            r#""terms":["one\nnothing"],"regex":true,"multiline":true,"mode":"lines""#,
            (2, 1),
        ),
        (
            r#""expr":{"and":[{"term":"printk"},{"term":"one"}]},"mode":"lines""#,
            (2, 4),
        ),
        (r#""terms":["printk"],"mode":"only""#, (4, 4)),
    ];
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let index = staged(tmp.path(), store_docs);
        for (params, (lines, matches)) in cases {
            let got = serve_stdio(
                &index,
                &[
                    &request(&format!("{{{params}}}")),
                    &request(&format!(r#"{{{params},"stats":true}}"#)),
                ],
            );
            let total = |i: usize| &got[i]["result"]["report"]["queries"][0]["total_matches"];
            assert_eq!(
                (total(0), total(1)),
                (&lines.into(), &matches.into()),
                "store_docs={store_docs} {params}"
            );
        }
    }
}

/// `index`'s manifest, recording served commit `id`.
pub(crate) fn pin(index: &Path, id: &str) {
    crate::manifest::rewrite(index, |m| {
        m.commit = Some(crate::manifest::Commit {
            vcs: "git".into(),
            id: id.into(),
        });
        // An index that records a commit has no reason to give.
        m.why_no_commit = None;
    });
}

/// A cwd below the served tree scopes a query, unless the query is pinned
/// to the served commit: then only its `paths` scope it.
#[test]
fn a_pinned_query_is_scoped_by_its_paths_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &TWO_FILES);
    std::fs::create_dir(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub/c.c"), "printk sub\n").unwrap();
    let index = folder.join(".fmgrep");
    index_it(&folder, &index, true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    let cwd = std::fs::canonicalize(folder.join("sub")).unwrap();
    let ask = |extra: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"files","cwd":{:?}{extra}}}}}"#,
            cwd.display().to_string()
        )
    };
    let pinned = format!(r#","commit":"{id}""#);
    let sub = format!(r#"{pinned},"paths":[{{"path":"sub","name":""}}]"#);
    let got = serve_stdio(&index, &[&ask(""), &ask(&pinned), &ask(&sub)]);
    let text = |i: usize| got[i]["result"]["text"].as_str().unwrap().to_owned();
    assert_eq!(text(0), "c.c\n");
    assert_eq!(text(1), "a.c\nb.c\nsub/c.c\n");
    assert_eq!(text(2), "c.c\n");
}

/// A query's skip list leaves files out of every mode: of the matches, of
/// the counts and of rg's corpus summary, whose bytes lose the skipped
/// files' less their BOM. The list needs `commit` and `stream`.
#[test]
fn a_skip_list_leaves_files_out() {
    let tmp = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8]); 4] = [
        ("a.c", b"printk a\n"),
        ("d/b.c", b"\xEF\xBB\xBFprintk b\n"),
        ("d/c.c", b"printk c\n"),
        ("e.c", b"printk e printk\n"),
    ];
    let folder = stage_corpus(tmp.path(), &files[..1]);
    for (rel, bytes) in &files[1..] {
        std::fs::create_dir_all(folder.join(rel).parent().unwrap()).unwrap();
        std::fs::write(folder.join(rel), bytes).unwrap();
    }
    let index = tmp.path().join("idx");
    index_it(&folder, &index, true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    let ask = |mode: &str, skip: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"{mode}","commit":"{id}","stream":true,"skip":{skip}}}}}"#
        )
    };
    let skip = r#"["d/","e.c"]"#;
    let mut input = String::new();
    for mode in ["counts", "files", "json_matches"] {
        input.push_str(&ask(mode, skip));
        input.push('\n');
    }
    let mut out = Vec::new();
    let words = argv(&["serve", "--stdio", &index.display().to_string()]);
    dispatch_to(&words, &mut input.as_bytes(), &mut out, false).unwrap();
    let text = String::from_utf8(out).unwrap();
    let counts: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let q = &counts["result"]["queries"][0];
    assert_eq!(
        (&q["total_matches"], &q["docs_matched"]),
        (&1.into(), &1.into())
    );
    let docs: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix(r#"{"doc":""#))
        .map(|l| l.split('"').next().unwrap())
        .collect();
    assert_eq!(docs, ["a.c", "a.c"], "{text}");
    // One doc of 9 bytes is left of 4 docs of 9, 12 (a BOM), 9 and 16;
    // only rg's JSON summary prints the bytes, so only it reads the BOMs.
    let corpus: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with(r#"{"corpus""#))
        .collect();
    assert_eq!(corpus.last(), Some(&r#"{"corpus":[1,9]}"#), "{text}");

    for (params, why) in [
        (
            r#""skip":["a.c"],"commit":"x""#,
            "skip needs commit and stream",
        ),
        (
            r#""skip":["a.c"],"stream":true"#,
            "skip needs commit and stream",
        ),
    ] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],{params}}}}}"#
        );
        let got = serve_stdio(&index, &[&line]);
        assert_eq!(got[0]["error"]["code"], -32602, "{params}");
        assert_eq!(
            got[0]["error"]["message"],
            format!("invalid params: {why}"),
            "{params}"
        );
    }
    let many: Vec<String> = (0..10_001).map(|i| format!("f{i}")).collect();
    let line = ask("files", &serde_json::to_string(&many).unwrap());
    let got = serve_stdio(&index, &[&line]);
    assert_eq!(
        got[0]["error"]["message"],
        "invalid params: skip lists 10001 files; the limit is 10000"
    );
}

/// Under `stats`, the corpus leaves out the skip list's files too: of the
/// whole index, BOMs less, and of the files a glob keeps, BOMs counted.
#[test]
fn a_skip_list_leaves_files_out_of_the_stats_corpus() {
    let tmp = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8]); 4] = [
        ("a.c", b"printk a\n"),
        ("d/b.c", b"\xEF\xBB\xBFprintk b\n"),
        ("d/c.c", b"printk c\n"),
        ("e.c", b"printk e printk\n"),
    ];
    let folder = stage_corpus(tmp.path(), &files[..1]);
    for (rel, bytes) in &files[1..] {
        std::fs::create_dir_all(folder.join(rel).parent().unwrap()).unwrap();
        std::fs::write(folder.join(rel), bytes).unwrap();
    }
    let index = tmp.path().join("idx");
    index_it(&folder, &index, true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    for (more, want) in [
        (r#""skip":["d/","e.c"]"#, "[1,9]"),
        (r#""skip":["e.c"]"#, "[3,27]"),
        (r#""skip":["e.c"],"globs":["*.c"]"#, "[3,27]"),
        (r#""skip":["e.c"],"globs":["!a.c"]"#, "[2,21]"),
        (r#""skip":["d/c.c"],"globs":["d/*"]"#, "[1,12]"),
    ] {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"lines","stats":true,"commit":"{id}","stream":true,{more}}}}}"#
        );
        let mut out = Vec::new();
        let words = argv(&["serve", "--stdio", &index.display().to_string()]);
        dispatch_to(&words, &mut line.as_bytes(), &mut out, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        let corpus = text.lines().find(|l| l.starts_with(r#"{"corpus""#));
        assert_eq!(
            corpus,
            Some(format!(r#"{{"corpus":{want}}}"#).as_str()),
            "{more}: {text}"
        );
    }
}

/// A skip list of every file, one of them with a BOM, leaves a corpus of
/// no doc and no byte, in every mode.
#[test]
fn a_skip_list_of_every_file_leaves_no_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"\xEF\xBB\xBFprintk a\n")]);
    let index = tmp.path().join("idx");
    index_it(&folder, &index, true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    let mut input = String::new();
    for mode in ["files", "json_matches"] {
        input.push_str(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"{mode}","commit":"{id}","stream":true,"skip":["a.c"]}}}}"#
        ));
        input.push('\n');
    }
    let mut out = Vec::new();
    let words = argv(&["serve", "--stdio", &index.display().to_string()]);
    dispatch_to(&words, &mut input.as_bytes(), &mut out, false).unwrap();
    let text = String::from_utf8(out).unwrap();
    let corpus: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with(r#"{"corpus""#))
        .collect();
    assert_eq!(corpus, [r#"{"corpus":[0,0]}"#; 2], "{text}");
}

/// A skipped file's BOM that cannot be read, here from a cut `docs.shard`,
/// fails the query, as a read of its text would: the corpus cannot be
/// counted without it.
#[test]
fn a_skip_list_whose_bom_cannot_be_read_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"\xEF\xBB\xBFprintk a\n")]);
    let index = tmp.path().join("idx");
    index_it(&folder, &index, true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    let shard = index.join(crate::manifest::DOCS_SHARD);
    std::fs::write(&shard, b"").unwrap();
    let input = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"json_matches","commit":"{id}","stream":true,"skip":["a.c"]}}}}"#
    );
    let mut out = Vec::new();
    let words = argv(&["serve", "--stdio", &index.display().to_string()]);
    dispatch_to(&words, &mut input.as_bytes(), &mut out, false).unwrap();
    let text = String::from_utf8(out).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    let want = format!("error: cannot read {}: ", shard.display());
    let message = last["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with(&want), "{text}");
    assert!(!text.contains(r#"{"corpus""#), "{text}");
}

/// A pinned query whose globs keep it from every file left after its skip
/// list reports so; an unpinned one still fails.
#[test]
fn a_pinned_query_that_searched_no_file_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&index, id);
    let ask = |params: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"files","stream":true{params}}}}}"#
        )
    };
    let responses = |requests: &[&str]| -> Vec<serde_json::Value> {
        let got = serve_stdio(&index, requests);
        got.into_iter().filter(|v| v.get("id").is_some()).collect()
    };
    let pinned = format!(r#","globs":["a.c"],"commit":"{id}","skip":["a.c"]"#);
    let got = responses(&[&ask(&pinned), &ask(r#","globs":["x"]"#)]);
    assert_eq!(got[0]["result"]["report"]["none_searched"], true, "{got:?}");
    assert_eq!(
        got[1]["error"]["message"],
        "error: no files were searched: the globs exclude every file"
    );
    let got = responses(&[&ask(&format!(r#","globs":["a.c"],"commit":"{id}""#))]);
    assert!(
        got[0]["result"]["report"].get("none_searched").is_none(),
        "{got:?}"
    );
}

/// A query pinned to another format or served commit is refused with
/// -32001; one pinned to this server's is answered.
#[test]
fn a_query_pinned_to_another_index_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let plain = staged(&tmp.path().join("plain"), true);
    let pinned = staged(&tmp.path().join("pinned"), true);
    let id = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    pin(&pinned, id);
    let ask = |params: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],{params}}}}}"#
        )
    };
    let refused = |index: &Path, params: &str, message: &str| {
        let got = serve_stdio(index, &[&ask(params)]);
        assert_eq!(got[0]["error"]["code"], -32001, "{params}: {got:?}");
        assert_eq!(got[0]["error"]["message"], message, "{params}");
    };
    let format = crate::manifest::MANIFEST_FORMAT;
    let ours = format!("this server serves commit {id} of index format {format}");
    refused(&pinned, r#""format":7"#, &ours);
    refused(&pinned, r#""commit":"ffff""#, &ours);
    refused(&pinned, &format!(r#""format":7,"commit":"{id}""#), &ours);
    let none = format!("this server serves no commit, of index format {format}");
    refused(&plain, &format!(r#""commit":"{id}""#), &none);
    for (index, params) in [
        (&pinned, format!(r#""format":{format},"commit":"{id}""#)),
        (&plain, format!(r#""format":{format}"#)),
    ] {
        let got = serve_stdio(index, &[&ask(&params)]);
        assert_eq!(
            got[0]["result"]["queries"][0]["total_matches"], 4,
            "{params}"
        );
    }
}

#[test]
fn malformed_requests_are_refused_and_serving_continues() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let cases: [(&str, i64, serde_json::Value); 17] = [
        ("{not json", -32700, serde_json::Value::Null),
        (
            r#"[{"jsonrpc":"2.0","id":1,"method":"status"}]"#,
            -32600,
            serde_json::Value::Null,
        ),
        (r#""status""#, -32600, serde_json::Value::Null),
        (
            r#"{"jsonrpc":"1.0","id":2,"method":"status"}"#,
            -32600,
            2.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","method":"status"}"#,
            -32600,
            serde_json::Value::Null,
        ),
        (r#"{"jsonrpc":"2.0","id":3,"method":7}"#, -32600, 3.into()),
        (
            r#"{"jsonrpc":"2.0","id":4,"method":"search"}"#,
            -32601,
            4.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":5,"method":"query","params":{"terms":["a"],"bogus":1}}"#,
            -32602,
            5.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":6,"method":"query","params":{"terms":"a"}}"#,
            -32602,
            6.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":7,"method":"query","params":{"terms":["a"],"approx_counts":true}}"#,
            -32602,
            7.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":8,"method":"query","params":{"terms":["("],"regex":true}}"#,
            -32000,
            8.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":10,"method":"query","params":{"terms":["a"],"mode":"lines","color":"auto"}}"#,
            -32602,
            10.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":11,"method":"query","params":{"terms":["a"],"mode":"bogus"}}"#,
            -32602,
            11.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":12,"method":"query","params":{"terms":["a"],"mode":"lines","context":{"before":-1}}}"#,
            -32602,
            12.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":13,"method":"probe","params":{"queries":[]}}"#,
            -32601,
            13.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":14,"method":"manifest"}"#,
            -32601,
            14.into(),
        ),
        (
            r#"{"jsonrpc":"2.0","id":15,"id":16,"method":"status","params":}"#,
            -32700,
            serde_json::Value::Null,
        ),
    ];
    let mut requests: Vec<&str> = cases.iter().map(|c| c.0).collect();
    requests.push(r#"{"jsonrpc":"2.0","id":9,"method":"query","params":{"terms":["printk"]}}"#);
    let got = serve_stdio(&index, &requests);
    assert_eq!(got.len(), cases.len() + 1, "{got:?}");
    for ((line, code, id), response) in cases.iter().zip(&got) {
        assert_eq!(response["error"]["code"], *code, "{line}: {response}");
        assert_eq!(response["id"], *id, "{line}: {response}");
        assert!(response.get("result").is_none(), "{line}: {response}");
    }
    assert_eq!(
        got[10]["error"]["message"],
        query_it_err(&index, false, &["("])
            .split("\nhint:")
            .next()
            .unwrap()
    );
    let old = got[9]["error"]["message"].as_str().unwrap();
    assert!(
        old.starts_with("invalid params: unknown field `approx_counts`, expected one of"),
        "{old}"
    );
    assert_eq!(
        result_report(&got[cases.len()]),
        timeless(query_it(&index, false, &["printk"]))
    );
}

/// A request is read without a tree of its params: the refusals that 0.2.0
/// gave for params that are missing, null or lack `terms` are the same.
#[test]
fn a_request_without_params_or_terms_is_refused_as_before() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let got = serve_stdio(
        &index,
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"query"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"query","params":null}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"query","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"query","params":{"terms":[]}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"query","params":[1]}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"status","params":{"x":[1,{"y":2}]}}"#,
            r#"{"jsonrpc":"2.0","id":7,"id":8,"method":"status"}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"query","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"query","params":[["printk"]]}"#,
        ],
    );
    let said = |i: usize| got[i]["error"]["message"].as_str().unwrap_or("");
    let codes: Vec<_> = got.iter().map(|r| r["error"]["code"].as_i64()).collect();
    assert_eq!(
        codes,
        [
            Some(-32602),
            Some(-32602),
            Some(-32602),
            None,
            Some(-32602),
            None,
            Some(-32600),
            Some(-32602),
            Some(-32602),
        ]
    );
    assert!(said(0).starts_with("invalid params: invalid type: null, expected struct QueryParams"));
    assert!(said(1).starts_with("invalid params: invalid type: null, expected struct QueryParams"));
    assert_eq!(said(2), "invalid params: missing field `terms`");
    assert!(said(4).starts_with("invalid params: invalid type: integer `1`, expected a sequence"));
    assert!(got[3].get("result").is_some(), "empty terms are answered");
    assert_eq!(got[5]["result"]["files"], 2, "a status ignores its params");
    // 0.2.0 kept the last of two equal keys; this server refuses the line.
    assert_eq!(
        said(6),
        "invalid request: duplicate field `id` at line 1 column 28"
    );
    assert_eq!(said(7), "invalid params: missing field `terms`");
    assert_eq!(said(8), "invalid params: missing field `terms`");
}

/// Forwards every write to the test thread.
struct Chan(mpsc::Sender<Vec<u8>>);

impl Write for Chan {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

type Server = std::thread::JoinHandle<Result<Outcome, String>>;

/// The flags of a server of a tree that does not change while it serves.
const FIXED: &[&str] = &["--no-watch"];

/// `serve <flags>` on an ephemeral port, with this thread's watchman
/// hooks; returns its readiness address.
fn spawn_server(index: &Path, flags: &[&str]) -> (String, Server) {
    let (tx, rx) = mpsc::channel();
    let mut words = argv(&["serve", &index.display().to_string()]);
    words.extend(argv(flags));
    let hooks = Hooks::here();
    let server = std::thread::spawn(move || {
        hooks.apply();
        dispatch_to(&words, &mut &b""[..], &mut Chan(tx), false)
    });
    let mut ready = Vec::new();
    while !ready.ends_with(b"\n") {
        ready.extend(rx.recv().expect("readiness line"));
    }
    (
        String::from_utf8(ready).unwrap().trim_end().to_owned(),
        server,
    )
}

fn client(addr: &str, words: &[&str]) -> Result<(Outcome, String), String> {
    let mut all = argv(&["--server", addr]);
    all.extend(argv(words));
    let mut out = Vec::new();
    let outcome = dispatch_to(&all, &mut &b""[..], &mut out, false)?;
    Ok((outcome, String::from_utf8(out).unwrap()))
}

/// `status --server addr --json`: the server's reply.
fn status_of(addr: &str) -> Result<(Outcome, String), String> {
    let all = argv(&["status", "--server", addr, "--json"]);
    let mut out = Vec::new();
    let outcome = dispatch_to(&all, &mut &b""[..], &mut out, false)?;
    Ok((outcome, String::from_utf8(out).unwrap()))
}

#[test]
fn serve_tcp_round_trip() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let index = staged(tmp.path(), store_docs);
        let (addr, server) = spawn_server(&index, FIXED);
        for term in ["printk", "aa", "pr[i1]ntk"] {
            let (_, json) = client(&addr, &["--json", "--", term]).unwrap();
            let report: OutputReport = serde_json::from_str(json.trim_end()).unwrap();
            assert_eq!(
                serde_json::to_string(&report).unwrap(),
                json.trim_end(),
                "store_docs={store_docs} {term}"
            );
            assert_eq!(
                timeless(report),
                timeless(query_it(&index, false, &[term])),
                "store_docs={store_docs} {term}"
            );
        }

        let (_, human) = client(&addr, &["-i", "--approx-counts", "--", "PRINTK"]).unwrap();
        assert_eq!(
            human, "PRINTK: 4 matches in 2 files\n",
            "store_docs={store_docs}"
        );
        let (_, lines) = client(&addr, &["-i", "--", "PRINTK"]).unwrap();
        assert_eq!(
            lines, "a.c:printk one\na.c:printk two printk\nb.c:tail printk\n",
            "store_docs={store_docs}"
        );

        let (outcome, status) = status_of(&addr).unwrap();
        assert!(matches!(outcome, Outcome::Done), "store_docs={store_docs}");
        let status: serde_json::Value = serde_json::from_str(status.trim_end()).unwrap();
        assert_eq!(status["files"], 2, "store_docs={store_docs}");

        let (_, quiet) = client(&addr, &["--shutdown"]).unwrap();
        assert_eq!(quiet, "", "store_docs={store_docs}");
        assert!(
            matches!(server.join().unwrap(), Ok(Outcome::Done)),
            "store_docs={store_docs}"
        );
    }
}

/// `f` on its own thread, or a failure when it takes over 20 s: a server
/// that answers one connection at a time makes these tests wait, not fail.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    let hooks = Hooks::here();
    std::thread::spawn(move || {
        hooks.apply();
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("{what} took over 20 s"))
}

/// A connection that sends nothing, or the half of a request, holds up
/// nobody else.
#[test]
fn a_query_is_answered_beside_connections_that_say_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let (addr, server) = spawn_server(&index, FIXED);
    let silent = std::net::TcpStream::connect(&addr).unwrap();
    let mut half = std::net::TcpStream::connect(&addr).unwrap();
    half.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["x""#)
        .unwrap();
    let mut stalled = std::net::TcpStream::connect(&addr).unwrap();
    stalled
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"status\"}\n")
        .unwrap();
    let a = addr.clone();
    let (_, listed) = within("a query beside idle connections", move || {
        client(&a, &["-l", "--", "printk"]).unwrap()
    });
    assert_eq!(listed, "a.c\nb.c\n");
    // A shutdown ends the server although those connections are open.
    let a = addr.clone();
    within("a shutdown beside idle connections", move || {
        client(&a, &["--shutdown"]).unwrap()
    });
    let done = within("the server's exit", move || server.join().unwrap());
    assert!(matches!(done, Ok(Outcome::Done)));
    drop((silent, half, stalled));
}

/// Requests sent at once on one connection are answered in order, whatever
/// they are, and a connection that dies mid-request ends only itself.
#[test]
fn one_connection_is_answered_in_request_order() {
    use std::io::{BufRead, BufReader};
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let (addr, server) = spawn_server(&index, FIXED);
    let mut dead = std::net::TcpStream::connect(&addr).unwrap();
    dead.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["x""#)
        .unwrap();
    drop(dead);
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"status"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"query","params":{"terms":["printk"]}}"#,
        "{bad",
        "[1]",
        r#"{"jsonrpc":"2.0","id":"five","method":"query","params":{"terms":["aa"]}}"#,
    ];
    let a = addr.clone();
    let got = within("pipelined requests", move || {
        let mut s = std::net::TcpStream::connect(&a).unwrap();
        s.write_all(format!("{}\n", requests.join("\n")).as_bytes())
            .unwrap();
        let mut lines = BufReader::new(s).lines();
        (0..requests.len())
            .map(|_| serde_json::from_str::<serde_json::Value>(&lines.next().unwrap().unwrap()))
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    });
    let ids: Vec<_> = got.iter().map(|r| r["id"].clone()).collect();
    let want = [
        serde_json::json!(1),
        serde_json::json!(2),
        serde_json::json!(null),
        serde_json::json!(null),
        serde_json::json!("five"),
    ];
    assert_eq!(ids, want);
    let codes: Vec<_> = got.iter().map(|r| r["error"]["code"].as_i64()).collect();
    assert_eq!(codes, [None, None, Some(-32700), Some(-32600), None]);
    assert_eq!(got[1]["result"]["queries"][0]["total_matches"], 4);
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

/// What the client sends for a pattern, a text under -F and the empty
/// pattern is what a local search answers.
#[test]
fn a_server_reads_patterns_and_fixed_strings_as_a_local_search_does() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let (addr, server) = spawn_server(&index, FIXED);
    for words in [
        &["--", "pr.ntk"][..],
        &["-F", "--", "pr.ntk"],
        &["-F", "--", "printk"],
        &["--", "^a+$"],
        &["-F", "--", ""],
        &["--", ""],
        &["-c", "--", ""],
        &["-i", "-S", "--", "PRINTK"],
        &["-S", "--", "printk"],
        &["--and", "-e", "printk", "-e", "pr.ntk"],
        &["-F", "--and", "-e", "printk", "-e", "pr.ntk"],
        &["-e", "printk", "-e", "pr.ntk"],
    ] {
        let local = output(&words_of(&index, words), false).unwrap();
        let served = client(&addr, words).unwrap().1;
        assert_eq!(served.as_bytes(), local.as_slice(), "{words:?}");
    }
    assert!(client(&addr, &["--", "("]).is_err());
    let hint = client(&addr, &["--", "("]).err().unwrap();
    assert!(
        hint.ends_with("hint: to search for the text as it is, pass -F"),
        "{hint}"
    );
    assert!(client(&addr, &["-F", "--", "("]).is_ok());
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

fn words_of(index: &Path, words: &[&str]) -> Vec<String> {
    let mut all = argv(&["--index", &index.display().to_string()]);
    all.extend(argv(words));
    all
}

#[test]
fn server_errors_surface_on_the_client() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let (addr, server) = spawn_server(&index, FIXED);
    let query = query_it_err(&index, false, &["("]);
    assert_eq!(
        client(&addr, &["--", "("]).err().unwrap(),
        format!("error: server: {}", query.strip_prefix("error: ").unwrap())
    );
    // The server survives the error.
    assert!(client(&addr, &["--", "printk"]).is_ok());
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
    // Tests run at once: another one's server can take the freed port, and
    // answer, or close while this client talks to it.
    if let Err(gone) = status_of(&addr) {
        let refused = format!("error: cannot reach the server at {addr}: ");
        let reset = format!("error: {addr}: ");
        assert!(
            gone.starts_with(&refused) || gone.starts_with(&reset),
            "{gone}"
        );
    }
}

fn serve_err(index: &Path) -> String {
    match dispatch(argv(&[
        "serve",
        "--stdio",
        "--no-watch",
        &index.display().to_string(),
    ])) {
        Err(e) => e,
        Ok(_) => panic!("serve must refuse {}", index.display()),
    }
}

#[test]
fn serve_load_refusals_match_query() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let path = index.join(crate::manifest::MANIFEST_BIN);
    let original = std::fs::read(&path).unwrap();
    for (at, value) in [(8, 1u64), (16, 7), (8, 12)] {
        std::fs::write(&path, &original).unwrap();
        let width = if at == 8 { 4 } else { 8 };
        crate::manifest::patch(&index, at, &value.to_le_bytes()[..width]);
        assert_eq!(
            serve_err(&index),
            query_it_err(&index, false, &["printk"]),
            "{at}"
        );
    }
}

#[test]
fn serve_refuses_an_index_without_its_documents() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    std::fs::remove_file(index.join(DOCS_SHARD)).unwrap();
    let want = format!("error: {} has no docs.shard", index.display());
    assert_eq!(serve_err(&index), want);
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let tree = read_manifest(&index).unwrap().corpus_root.unwrap();
    std::fs::rename(&tree, tmp.path().join("moved")).unwrap();
    assert_eq!(
        serve_err(&index),
        format!("error: {tree} is not a directory")
    );
    std::fs::rename(tmp.path().join("moved"), &tree).unwrap();
    std::fs::remove_file(index.join("docs.stamps")).unwrap();
    let want = format!("error: {} has no docs.stamps", index.display());
    assert_eq!(serve_err(&index), want);
}

#[test]
fn serve_refuses_a_tree_missing_most_files() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let tree = read_manifest(&index).unwrap().corpus_root.unwrap();
    std::fs::remove_file(Path::new(&tree).join("a.c")).unwrap();
    let status = r#"{"jsonrpc":"2.0","id":1,"method":"status"}"#;
    assert_eq!(serve_stdio(&index, &[status])[0]["result"]["files"], 2);
    std::fs::remove_file(Path::new(&tree).join("b.c")).unwrap();
    let root = std::fs::canonicalize(&tree).unwrap();
    let want = format!(
        "error: 2 of 2 indexed files are missing under {}",
        root.display()
    );
    assert_eq!(serve_err(&index), want);
}

#[test]
fn serve_reads_a_moved_tree_through_its_dotdir() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let want = timeless(query(&index, &[], &["pr[i1]ntk"]).unwrap());
    let folder = tmp.path().join("corpus");
    index_it(&folder, &folder.join(INDEX_DIR), false);
    let moved = tmp.path().join("moved");
    std::fs::rename(&folder, &moved).unwrap();
    let words = argv(&[
        "serve",
        "--stdio",
        "--no-watch",
        &moved.display().to_string(),
    ]);
    let request = r#"{"jsonrpc":"2.0","id":1,"method":"query","params":{"terms":["pr[i1]ntk"],"regex":true}}"#;
    let mut out = Vec::new();
    let served = dispatch_to(
        &words,
        &mut format!("{request}\n").as_bytes(),
        &mut out,
        false,
    );
    assert!(matches!(served, Ok(Outcome::Done)));
    let response: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result_report(&response), want);
}

/// `total_matches` of each of `terms`, searched in turn over `addr`.
fn served_totals(addr: &str, terms: &[&str]) -> Vec<u64> {
    let total = |term: &&str| {
        let (_, json) = client(addr, &["--json", "--", term]).unwrap();
        let report: OutputReport = serde_json::from_str(json.trim_end()).unwrap();
        report.queries[0].total_matches
    };
    terms.iter().map(total).collect()
}

/// A private daemon that watches `corpus`, which servers started on this
/// thread ask, keeping their records in `<tmp>/cache`; `None` without
/// watchman.
#[cfg(unix)]
pub(super) fn watching(tmp: &Path, corpus: &Path) -> Option<super::watchman::Daemon> {
    let daemon = super::watchman::Daemon::start()?;
    daemon.watch(corpus);
    WATCHMAN.set(Some(daemon.sock.clone()));
    CACHE.set(Some(tmp.join("cache")));
    Some(daemon)
}

#[test]
fn serve_rescans_stale_files_per_request() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let corpus = tmp.path().join("corpus");
    std::fs::write(corpus.join("a.c"), b"printk\n").unwrap();
    let (addr, server) = spawn_server(&index, FIXED);
    assert_eq!(served_totals(&addr, &["printk", "pr[i1]ntk"]), [2, 2]);
    std::fs::write(corpus.join("a.c"), b"printk printk printk\n").unwrap();
    assert_eq!(
        served_totals(&addr, &["printk"]),
        [4],
        "a stale file is read per request"
    );
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

/// Each change is seen by the next query, with no wait: the server asks
/// watchman before it answers.
#[cfg(unix)]
#[test]
fn each_served_query_sees_the_changes_made_before_it() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let corpus = tmp.path().join("corpus");
    std::fs::write(corpus.join("ab.c"), b"printk before\n").unwrap();
    let Some(daemon) = watching(tmp.path(), &corpus) else {
        return;
    };
    let (addr, server) = spawn_server(&index, &[]);
    // What the server's start said, if it took no token.
    let notes = super::watched::notes();
    let said = &mut notes
        .into_iter()
        .find(|n| n.starts_with("watchman cannot say"));
    use super::served::served_on_time as on_time;
    let ask = |said: &mut Option<String>, terms: &[&str]| {
        on_time(&daemon, said, || served_totals(&addr, terms)).0
    };
    assert_eq!(ask(said, &["printk", "pr[i1]ntk"]), [5, 5]);
    std::fs::write(corpus.join("b.c"), b"aaaa\n").unwrap();
    assert_eq!(ask(said, &["printk"]), [4], "an edit");
    std::fs::create_dir_all(corpus.join("new/deep")).unwrap();
    std::fs::write(corpus.join("new/deep/n.c"), b"printk after printk\n").unwrap();
    std::fs::write(corpus.join("bin.dat"), b"printk\0").unwrap();
    assert_eq!(ask(said, &["printk", "pr[i1]ntk"]), [6, 6]);
    let list = || client(&addr, &["-l", "--", "printk"]).unwrap().1;
    assert_eq!(on_time(&daemon, said, list).0, "a.c\nab.c\nnew/deep/n.c\n");
    std::fs::remove_file(corpus.join("ab.c")).unwrap();
    std::fs::remove_file(corpus.join("a.c")).unwrap();
    assert_eq!(ask(said, &["printk"]), [2], "deletes");
    std::fs::write(corpus.join("ab.c"), b"printk back\n").unwrap();
    assert_eq!(ask(said, &["printk"]), [3], "back");
    assert_eq!(daemon.sent().last().unwrap(), "query");
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn serve_no_watch_sees_a_change_only_when_read() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let (addr, server) = spawn_server(&index, FIXED);
    std::fs::write(tmp.path().join("corpus").join("b.c"), b"aaaa\n").unwrap();
    assert_eq!(served_totals(&addr, &["printk"]), [4], "the index's count");
    assert_eq!(
        served_totals(&addr, &["pr[i1]ntk", "printk"]),
        [3, 3],
        "a read marks the file"
    );
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

/// Where a search asks watchman (here at any size), a `--no-watch` server
/// sends it nothing, at its start or before a query, and leaves the record
/// as the search wrote it.
#[cfg(unix)]
#[test]
fn serve_no_watch_asks_watchman_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let corpus = tmp.path().join("corpus");
    let Some(daemon) = watching(tmp.path(), &corpus) else {
        return;
    };
    ASK_FROM.set(Some(0));
    let search = || printed(&index, &["-l"], &["printk"]);
    assert_eq!(super::watched::on_time(&daemon, search), "a.c\nb.c\n");
    assert!(!daemon.sent().is_empty(), "a search asks");
    let record = |dir: &Path| {
        let files = std::fs::read_dir(dir.join("cache")).unwrap();
        files
            .map(|f| std::fs::read(f.unwrap().path()).unwrap())
            .collect::<Vec<_>>()
    };
    let before = record(tmp.path());
    std::fs::write(corpus.join("b.c"), b"aaaa\n").unwrap();
    let (addr, server) = spawn_server(&index, FIXED);
    assert_eq!(
        served_totals(&addr, &["printk"]),
        [3],
        "the stat pass at start"
    );
    std::fs::write(corpus.join("c.c"), b"printk\n").unwrap();
    assert_eq!(served_totals(&addr, &["printk"]), [3]);
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
    assert!(daemon.sent().is_empty(), "the server sent nothing");
    assert_eq!(record(tmp.path()), before);
}

/// A server that cannot use watchman at all refuses, before its readiness
/// line, unless `--no-watch`; a stored-docs index never needs it.
#[cfg(unix)]
#[test]
fn serve_refuses_without_watchman_unless_no_watch() {
    let status = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"status\"}\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(stage_corpus(tmp.path(), &TWO_FILES)).unwrap();
    let (files, docs) = (tmp.path().join("files"), tmp.path().join("docs"));
    index_it(&root, &files, false);
    index_it(&root, &docs, true);
    let dead = tmp.path().join("no-daemon.sock");
    let unreadable = format!(
        "cannot tell the filesystem of {} (Permission denied)",
        root.display()
    );
    let causes = [
        (None, None, "cannot run watchman (".to_owned()),
        (
            Some(dead.clone()),
            None,
            format!("no watchman daemon answers on {} (", dead.display()),
        ),
        (
            None,
            Some(Ok("nfs4".to_owned())),
            format!(
                "{} is on nfs4, a network or shared filesystem",
                root.display()
            ),
        ),
        (
            None,
            Some(Err(unreadable.clone())),
            format!("cannot tell the filesystem of {} (", root.display()),
        ),
    ];
    for (sock, mounts, cause) in causes {
        WATCHMAN.set(sock);
        FILESYSTEM.set(mounts);
        let serve = |index: &Path, flags: &[&str]| {
            let mut words = argv(&["serve", "--stdio", &index.display().to_string()]);
            words.extend(argv(flags));
            let mut out = Vec::new();
            let got = dispatch_to(&words, &mut &status[..], &mut out, false);
            (got, String::from_utf8(out).unwrap())
        };
        let (got, out) = serve(&files, &[]);
        let e = got.err().unwrap();
        let head = format!("error: cannot use watchman for {} ({cause}", root.display());
        let tail = "; `fmgrep serve` asks it before each query (pass --no-watch to serve a \
                    tree that does not change)";
        assert!(e.starts_with(&head) && e.ends_with(tail), "{e}");
        assert!(out.is_empty(), "{cause}: served nothing");
        for (index, flags) in [(&files, FIXED), (&docs, &[][..])] {
            let (got, out) = serve(index, flags);
            assert!(matches!(got, Ok(Outcome::Done)), "{cause} {flags:?}");
            assert_eq!(out.lines().count(), 1, "{cause} {flags:?}");
        }
    }
    WATCHMAN.set(None);
    FILESYSTEM.set(None);
}

/// A daemon that hangs at the start is late, not missing: the server
/// starts, checks every file, and asks again before each query.
#[cfg(unix)]
#[test]
fn serve_starts_while_watchman_hangs() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let corpus = tmp.path().join("corpus");
    let Some(daemon) = watching(tmp.path(), &corpus) else {
        return;
    };
    daemon.hang();
    let (addr, server) = spawn_server(&index, &[]);
    std::fs::write(corpus.join("b.c"), b"aaaa\n").unwrap();
    assert_eq!(served_totals(&addr, &["printk"]), [3]);
    daemon.resume();
    let late = "watchman cannot say what changed (watchman did not answer within 100 ms); \
                checked every file";
    assert_eq!(
        super::watched::notes(),
        [late],
        "once: the start and the query"
    );
    // Queries the test does not mean to be late; the server said `late`.
    let mut said = Some(late.to_owned());
    let mut ask = |terms: &[&str]| {
        let totals = || served_totals(&addr, terms);
        super::served::served_on_time(&daemon, &mut said, totals).0
    };
    std::fs::write(corpus.join("c.c"), b"printk\n").unwrap();
    assert_eq!(ask(&["printk"]), [4]);
    let takes = super::watched::TAKES;
    assert_eq!(daemon.sent(), takes, "a first token, nothing more");
    let once = "checked every file once (no token from an earlier query); the next query asks \
                watchman";
    assert_eq!(super::watched::notes(), [once]);
    std::fs::write(corpus.join("d.c"), b"printk\n").unwrap();
    assert_eq!(ask(&["printk"]), [5]);
    assert_eq!(daemon.sent(), ["clock", "query"], "asked");
    let again = "each query re-checks only what watchman reports again";
    assert_eq!(super::watched::notes(), [again]);
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn serve_no_watch_finds_only_files_added_before_load() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), false);
    let corpus = tmp.path().join("corpus");
    std::fs::write(corpus.join("ab.c"), b"printk before\n").unwrap();
    let (addr, server) = spawn_server(&index, FIXED);
    assert_eq!(served_totals(&addr, &["printk"]), [5]);
    std::fs::write(corpus.join("c.c"), b"printk after\n").unwrap();
    assert_eq!(served_totals(&addr, &["printk"]), [5]);
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

const AND_EXPR: &str = r#"{"and":[{"term":"printk"},{"or":[{"regex":"a{3}"},{"term":"one"}]}]}"#;

fn query_expr(index: &Path, flags: &[&str], expr: &str) -> OutputReport {
    query(index, &[&["--expr-json", expr][..], flags].concat(), &[]).unwrap()
}

#[test]
fn serve_query_takes_expr() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let index = staged(tmp.path(), store_docs);
        let got = serve_stdio(
            &index,
            &[
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"expr":{AND_EXPR}}}}}"#
                ),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":2,"method":"query","params":{{"terms":[],"expr":{AND_EXPR},"ignore_case":true}}}}"#
                ),
            ],
        );
        assert_eq!(
            result_report(&got[0]),
            timeless(query_expr(&index, &[], AND_EXPR)),
            "store_docs={store_docs}"
        );
        assert_eq!(
            result_report(&got[1]),
            timeless(query_expr(&index, &["-i"], AND_EXPR)),
            "store_docs={store_docs}"
        );
        let expr = &got[0]["result"]["queries"][0];
        assert_eq!(
            expr["term"], "printk AND (/a{3}/ OR one)",
            "store_docs={store_docs}"
        );
        assert_eq!(expr["docs_matched"], 2, "store_docs={store_docs}");
        assert_eq!(
            expr["leaves"][0]["term"], "printk",
            "store_docs={store_docs}"
        );
    }
}

#[test]
fn serve_refuses_bad_expr_params() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let cases: [(&str, i64, &str); 6] = [
        (
            r#"{"terms":["a"],"expr":{"term":"a"}}"#,
            -32602,
            "an expression takes no terms",
        ),
        (
            r#"{"expr":{"term":"a"},"regex":true}"#,
            -32602,
            "an expression takes no regex flag",
        ),
        (r#"{"expr":{"and":[]}}"#, -32602, "at least one operand"),
        (
            r#"{"expr":{"not":{"term":"a"}}}"#,
            -32602,
            "unknown variant",
        ),
        (r#"{}"#, -32602, "missing field `terms`"),
        (r#"{"expr":{"regex":"("}}"#, -32000, "regex parse error"),
    ];
    let mut requests: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, (params, _, _))| {
            format!(r#"{{"jsonrpc":"2.0","id":{i},"method":"query","params":{params}}}"#)
        })
        .collect();
    requests.push(format!(
        r#"{{"jsonrpc":"2.0","id":99,"method":"query","params":{{"expr":{AND_EXPR}}}}}"#
    ));
    let got = serve_stdio(
        &index,
        &requests.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(got.len(), cases.len() + 1, "{got:?}");
    for ((params, code, want), response) in cases.iter().zip(&got) {
        assert_eq!(response["error"]["code"], *code, "{params}: {response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains(want),
            "{params}: {response}"
        );
    }
    assert_eq!(
        result_report(&got[cases.len()]),
        timeless(query_expr(&index, &[], AND_EXPR))
    );
}

#[test]
fn server_expr_json_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let (addr, server) = spawn_server(&index, FIXED);
    let want = timeless(query_expr(&index, &[], AND_EXPR));
    let (_, json) = client(&addr, &["--json", "--expr-json", AND_EXPR]).unwrap();
    assert_eq!(
        timeless(serde_json::from_str::<OutputReport>(json.trim_end()).unwrap()),
        want
    );
    let mut out = Vec::new();
    let words = argv(&["--server", &addr, "--json", "--expr-json", "-"]);
    dispatch_to(&words, &mut AND_EXPR.as_bytes(), &mut out, false).unwrap();
    assert_eq!(
        timeless(serde_json::from_slice::<OutputReport>(&out).unwrap()),
        want
    );
    let (_, human) = client(&addr, &["--approx-counts", "--expr-json", AND_EXPR]).unwrap();
    assert_eq!(
        human,
        "printk AND (/a{3}/ OR one): 6 matches in 2 files\n  printk: 4 matches\n  /a{3}/: 1 match\n  one: 1 match\n"
    );
    // A query's stdin expression answers as the inline one.
    let mut out = Vec::new();
    let words = argv(&[
        "--index",
        &index.display().to_string(),
        "--json",
        "--expr-json",
        "-",
    ]);
    dispatch_to(&words, &mut AND_EXPR.as_bytes(), &mut out, false).unwrap();
    assert_eq!(
        timeless(serde_json::from_slice::<OutputReport>(&out).unwrap()),
        want
    );
    // The deepest tree the parser takes, two nodes per group, is served.
    let deep = (0..30).fold("a".to_owned(), |e, _| format!("({e} AND b OR c)"));
    client(&addr, &["--expr", &deep]).unwrap();
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn served_searches_honour_the_filter() {
    use crate::tests::filter::{FILES, dotted_tree};
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let tree = dotted_tree(tmp.path(), "all", &FILES, store_docs);
        let (addr, server) = spawn_server(&tree.join(INDEX_DIR), FIXED);
        let sub = tree.join("sub").display().to_string();
        let b = tree.join("b.h").display().to_string();
        for (flags, terms) in [
            (&["-g", "*.c", "-l"][..], &["printk"][..]),
            (&["--iglob", "*.H", "-n"], &["printk"]),
            (
                &["-g", "!sub", "--json", "--approx-counts", "--or"],
                &["printk", "al[a-z]ha"],
            ),
            (&["-c"], &["printk", &sub]),
            (&["-g", "!*.h", "-l"], &["printk", &b, &sub]),
            (&["-g", "!z.c", "-l", "--expr", "printk AND alpha"], &[]),
        ] {
            let ctx = format!("store_docs={store_docs} {flags:?} {terms:?}");
            let (_, served) = client(
                &addr,
                &words(&[], flags, terms)
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            assert_eq!(
                untimed(flags, &served),
                untimed(flags, &printed(&tree, flags, terms)),
                "{ctx}"
            );
        }
        let err = client(&addr, &["-g", "*.zz", "--", "printk"])
            .err()
            .unwrap();
        assert_eq!(
            err,
            "error: server: no files were searched: the globs exclude every file"
        );
        client(&addr, &["--shutdown"]).unwrap();
        server.join().unwrap().unwrap();
    }
}

#[test]
fn a_path_needs_the_served_tree() {
    use crate::tests::filter::{FILES, dotted_tree};
    let tmp = tempfile::tempdir().unwrap();
    let tree = dotted_tree(tmp.path(), "all", &FILES, false);
    let index = tmp.path().join("docs");
    index_it(&tree, &index, true);
    let (addr, server) = spawn_server(&index, FIXED);
    let sub = tree.join("sub").display().to_string();
    let err = client(&addr, &["--", "printk", &sub]).err().unwrap();
    assert_eq!(
        err,
        format!(
            "error: this index holds copies of the files and records neither their tree nor a \
             commit, so {sub} cannot be placed in it; filter its paths with -g GLOB instead"
        )
    );
    client(&addr, &["--shutdown"]).unwrap();
    server.join().unwrap().unwrap();
}

mod text;

/// `render_corpus`, the files and bytes of a client's own search, which the
/// server adds to the statistics it renders: the sum, a refusal (-32602)
/// when there are no rendered statistics for it, and an overflow (-32000).
#[test]
fn render_corpus_adds_to_the_rendered_statistics() {
    let tmp = tempfile::tempdir().unwrap();
    let index = staged(tmp.path(), true);
    let ask = |mode: &str, extra: &str| -> String {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"query","params":{{"terms":["printk"],"mode":"{mode}","stream":true,"rendered":true{extra}}}}}"#
        );
        let input = format!("{req}\n");
        let mut out = Vec::new();
        let words = argv(&[
            "serve",
            "--stdio",
            "--no-watch",
            &index.display().to_string(),
        ]);
        assert!(dispatch_to(&words, &mut input.as_bytes(), &mut out, false).is_ok());
        String::from_utf8(out).unwrap()
    };
    let alone = ask("lines", r#","stats":true"#);
    assert!(alone.contains("\n2 files searched\n"), "{alone}");
    assert!(alone.contains("\n53 bytes searched\n"), "{alone}");
    let more = ask("lines", r#","stats":true,"render_corpus":[5,2]"#);
    assert!(more.contains("\n7 files searched\n"), "{more}");
    assert!(more.contains("\n55 bytes searched\n"), "{more}");
    let refused = ask("lines", r#","render_corpus":[5,2]"#);
    assert!(refused.contains(r#""code":-32602"#), "{refused}");
    assert!(
        refused.contains("render_corpus needs rendered statistics"),
        "{refused}"
    );
    // A report of counts prints no statistics: nothing to add to.
    let counts = ask("counts", r#","stats":true,"render_corpus":[5,2]"#);
    assert!(counts.contains(r#""code":-32602"#), "{counts}");
    let over = ask(
        "lines",
        &format!(r#","stats":true,"render_corpus":[{},1]"#, u64::MAX),
    );
    assert!(over.contains(r#""code":-32000"#), "{over}");
    assert!(over.contains("render_corpus files overflow"), "{over}");
}
