//! What only the binary shows: exit codes, stderr, the environment, the cwd.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

mod commit;
mod git;
mod globalwarn;
mod merged;
mod paths;
mod pinned;
mod proxy;
mod remote;
mod roundtrip;
mod serve;
mod verify;
#[cfg(unix)]
mod watched;
/// The private watchman daemon of the tests.
#[cfg(unix)]
use fmgrep_watchman::daemon as watchman;

fn fmgrep() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fmgrep"));
    cmd.env("WATCHMAN_SOCK", "/nonexistent")
        .env(
            "XDG_CACHE_HOME",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache"),
        )
        .env(
            "XDG_CONFIG_HOME",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("config"),
        )
        .env_remove("FMGREP_SERVER")
        // Outside any git checkout, unless a test says where: a search
        // through a server compares a checkout around its cwd.
        .current_dir(std::env::temp_dir());
    cmd
}

fn run<S: AsRef<OsStr>>(args: &[S]) -> Output {
    fmgrep().args(args).output().expect("spawn fmgrep")
}

fn run_in(dir: &Path, args: &[&str]) -> Output {
    fmgrep()
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn fmgrep")
}

fn combined_output(mut cmd: Command) -> (std::process::ExitStatus, String) {
    let (mut reader, writer) = std::io::pipe().unwrap();
    let mut child = cmd
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .spawn()
        .unwrap();
    drop(cmd);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
    (child.wait().unwrap(), text)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `b.bin` is non-UTF8; its high bytes stay control-free so the binary
/// filter keeps it.
const DOCS: [(&str, &[u8]); 3] = [
    ("a.bin", b"printk hello printk\n"),
    ("b.bin", b"\x80\x81 non-utf8 \xe9 blob printk"),
    ("c.bin", b"aaaa nothing here"),
];

/// `files` in `<tmp>/docs`.
fn stage_files(files: &[(&str, &[u8])]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    for (name, bytes) in files {
        std::fs::write(docs.join(name), bytes).unwrap();
    }
    (tmp, docs)
}

fn stage() -> (tempfile::TempDir, PathBuf) {
    stage_files(&DOCS)
}

/// `index <folder> --output <index> [--store-docs] <extra...>`.
fn index_argv(folder: &Path, index: &Path, store_docs: bool, extra: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "index".to_string(),
        folder.display().to_string(),
        "--output".into(),
        index.display().to_string(),
    ];
    if store_docs {
        argv.push("--store-docs".into());
    }
    argv.extend(extra.iter().map(|s| s.to_string()));
    argv
}

/// `docs` indexed into its sibling `idx`.
fn do_index(docs: &Path, store_docs: bool) -> PathBuf {
    let index = docs.with_file_name("idx");
    let out = run(&index_argv(docs, &index, store_docs, &[]));
    assert!(out.status.success(), "index: {}", stderr(&out));
    index
}

/// `--index <index> --json [-F] -- <term>`; for several terms, `--or` and
/// `-e` of each: one search of any of them.
fn query_argv(index: &Path, fixed: bool, terms: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "--index".to_string(),
        index.display().to_string(),
        "--json".into(),
    ];
    if fixed {
        argv.push("-F".into());
    }
    match terms {
        [one] => argv.extend(["--".to_string(), one.to_string()]),
        _ => {
            argv.push("--or".into());
            argv.extend(terms.iter().flat_map(|t| ["-e".to_string(), t.to_string()]));
        }
    }
    argv
}

/// `(total_matches, docs_matched)` of a `--json` report.
fn counts(stdout: &[u8]) -> Vec<(u64, u64)> {
    let report: serde_json::Value = serde_json::from_slice(stdout).expect("report JSON");
    let queries = report["queries"].as_array().expect("queries");
    queries
        .iter()
        .map(|q| {
            let n = |k: &str| q[k].as_u64().unwrap();
            (n("total_matches"), n("docs_matched"))
        })
        .collect()
}

/// `total_matches` of each leaf of the expression a `--or` report counts.
fn leaf_totals(stdout: &[u8]) -> Vec<u64> {
    let report: serde_json::Value = serde_json::from_slice(stdout).expect("report JSON");
    let leaves = report["queries"][0]["leaves"].as_array().expect("leaves");
    leaves
        .iter()
        .map(|l| l["total_matches"].as_u64().unwrap())
        .collect()
}

/// Killed on drop, so a failing test leaves no server behind.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    fn spawn(args: &[&str]) -> Self {
        Self::spawn_cmd(fmgrep().args(args))
    }

    fn spawn_cmd(cmd: &mut Command) -> Self {
        Server(
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn serve"),
        )
    }

    /// The readiness line: the bound address.
    fn addr(&mut self) -> String {
        let mut addr = String::new();
        BufReader::new(self.0.stdout.take().unwrap())
            .read_line(&mut addr)
            .unwrap();
        addr.trim_end().to_owned()
    }

    fn exits_cleanly(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "serve exited {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "serve did not exit after shutdown"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Processes that share a stderr pipe do not tear each other's lines: each
/// warning is one write.
#[test]
fn warnings_of_parallel_processes_in_one_pipe_are_whole_lines() {
    const FILES: usize = 1000;
    const PROCESSES: usize = 4;
    let tmp = tempfile::tempdir().unwrap();
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "text\n").unwrap();
    let mut expected = Vec::new();
    for i in 0..FILES {
        let name = format!("bin_{i:04}.dat");
        std::fs::write(docs.join(&name), b"\0\x01 binary").unwrap();
        let warning = format!("warning: skipping {name}: holds a NUL byte");
        expected.extend(std::iter::repeat_n(warning, PROCESSES));
    }
    let summary = format!(
        "skipped {FILES} non-text file(s) (binary or NUL); set FMGREP_VERBOSE=1 \
         or pass --verbose to list them"
    );
    expected.extend(std::iter::repeat_n(summary, PROCESSES));

    let (mut reader, writer) = std::io::pipe().unwrap();
    let mut children = Vec::new();
    for k in 0..PROCESSES {
        let index = tmp.path().join(format!("idx{k}"));
        let child = fmgrep()
            .args(["index", "-v"])
            .arg(&docs)
            .arg("--output")
            .arg(&index)
            .stdout(Stdio::null())
            .stderr(writer.try_clone().unwrap())
            .spawn()
            .unwrap();
        children.push(child);
    }
    drop(writer);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert!(text.ends_with('\n'));
    let mut lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), expected.len());
    lines.sort_unstable();
    expected.sort_unstable();
    for (line, want) in lines.into_iter().zip(expected) {
        assert_eq!(line, want);
    }
}

/// A stderr pipe whose reader has gone is not a reason to fail: `index -v`
/// finishes and writes its index. (A warning written with `eprintln!`
/// panics there, exit 101, and no index is left.)
#[test]
fn a_stderr_pipe_with_no_reader_does_not_fail_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), "text\n").unwrap();
    std::fs::write(docs.join("b.dat"), b"\0\x01 binary").unwrap();
    let index = tmp.path().join("idx");

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = fmgrep()
        .args(["index", "-v"])
        .arg(&docs)
        .arg("--output")
        .arg(&index)
        .stdout(Stdio::null())
        .stderr(writer)
        .status()
        .unwrap();
    assert!(status.success(), "index -v exited with {status}");
    assert!(index.join("manifest.bin").exists(), "no index was written");
}
