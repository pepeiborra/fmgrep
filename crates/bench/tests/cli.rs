//! The bench binary end to end: corpus refusals, a fixture run and a run in
//! place.

use std::path::Path;
use std::process::{Command, Output};

fn bench(cwd: &Path, env: &[(&str, &Path)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bench"));
    cmd.current_dir(cwd)
        .args(args)
        .env("WATCHMAN_SOCK", "/nonexistent")
        .env(
            "XDG_CACHE_HOME",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache"),
        );
    for var in [
        "FMGREP_CORPUS_GHC",
        "FMGREP_CORPUS_LINUX",
        "FMGREP_CORPUS_CHROMIUM",
        "FMGREP_CORPUS_AOSP",
        "FMGREP_BENCH_TGREP_BIN",
        "FMGREP_BENCH_ELGREP_BIN",
    ] {
        cmd.env_remove(var);
    }
    // Without tgrep or eg, so no machine-dependent note reaches stderr.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::split_paths(&path)
        .filter(|d| !d.join("tgrep").exists() && !d.join("eg").exists());
    cmd.env("PATH", std::env::join_paths(path).unwrap());
    for (var, val) in env {
        cmd.env(var, val);
    }
    cmd.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_refused(out: &Output, fragments: &[impl AsRef<str>]) {
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    for f in fragments.iter().map(AsRef::as_ref) {
        assert!(stderr.contains(f), "{f:?} not in {stderr}");
    }
}

fn clone_hint(id: &str) -> [String; 2] {
    let var = format!("FMGREP_CORPUS_{}=DIR", id.to_uppercase());
    [
        format!("scripts/bench.sh --corpus {id} [--repo-path DIR]"),
        var,
    ]
}

#[test]
fn missing_corpus_exits_2_naming_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent");
    let out = bench(dir.path(), &[("FMGREP_CORPUS_GHC", &absent)], &[]);
    assert_refused(&out, &clone_hint("ghc"));
    let default_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench");
    if !default_root.join("chromium").exists() {
        let out = bench(dir.path(), &[], &["--corpus", "chromium"]);
        assert_refused(&out, &clone_hint("chromium"));
    }
    if !default_root.join("aosp").exists() {
        let out = bench(dir.path(), &[], &["--corpus", "aosp"]);
        assert_refused(&out, &["--repo-path DIR", "FMGREP_CORPUS_AOSP=DIR"]);
        assert!(!text(&out.stderr).contains("to clone"));
    }
}

#[test]
fn empty_corpus_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("blob.bin"), b"a\x00b").unwrap();
    let out = bench(dir.path(), &[("FMGREP_CORPUS_GHC", dir.path())], &[]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("no indexable files"));
    assert!(out.stdout.is_empty());
}

#[test]
fn fixture_run_agrees_and_writes_markdown_and_trace() {
    if Command::new("rg").arg("--version").output().is_err() {
        eprintln!("skipped: rg is not on PATH");
        return;
    }
    let fmgrep = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    let rows = if fmgrep.is_file() { "rg,fmgrep" } else { "rg" };
    let dir = tempfile::tempdir().unwrap();
    let out = bench(
        dir.path(),
        &[],
        &["--fixture", "--rows", rows, "--trace", "t.jsonl"],
    );
    let md = text(&out.stdout);
    assert!(out.status.success(), "{md}\n{}", text(&out.stderr));
    assert!(
        md.starts_with("## fmgrep benchmark: ghc (FIXTURE)\n"),
        "{md}"
    );
    for row in rows.split(',') {
        assert!(md.contains(&format!("\n| {row} | ")), "{md}");
    }
    let n = rows.split(',').count();
    let agree = if n == 1 {
        "1 row agrees".into()
    } else {
        format!("{n} rows agree")
    };
    assert!(
        md.contains(&format!("verify: OK, {agree} on 44 queries")),
        "{md}"
    );
    let searched = rows.split(',').map(|r| format!("{r} 1"));
    let searched = searched.collect::<Vec<_>>().join(", ");
    let searched = format!("\n- files searched: {searched} (non-empty)\n");
    assert!(md.contains(&searched), "{md}");
    let trace = std::fs::read_to_string(dir.path().join("t.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = trace
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), n * 45, "{trace}");
    assert!(lines.iter().all(|v| v["fixture"] == true), "{trace}");
    for v in lines
        .iter()
        .filter(|v| v["type"] == "query" && !v["term"].as_str().unwrap().starts_with('/'))
    {
        let (lines, files) = (v["lines"].as_u64(), v["files"].as_u64());
        assert!(lines >= files && files > Some(0), "{v}");
    }
    let queries = lines.iter().filter(|v| v["type"] == "query");
    let mut kinds = std::collections::BTreeMap::new();
    for v in queries {
        let (term, kind) = (v["term"].as_str().unwrap(), v["term_kind"].as_str());
        let regex = term.starts_with('/') && !term.contains(" AND ");
        assert_eq!(kind == Some("regex"), regex, "{v}");
        *kinds.entry(kind.unwrap()).or_insert(0) += 1;
    }
    let per_kind = [
        ("-i", 4 * n),
        ("intersection", 5 * n),
        ("literal", 30 * n),
        ("regex", 5 * n),
    ];
    assert_eq!(kinds, per_kind.into(), "{trace}");
}

/// Every file under `root` but `.git`, with its modification time.
fn snapshot(root: &Path) -> Vec<(std::path::PathBuf, std::time::SystemTime)> {
    let mut all = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() && !path.ends_with(".git") {
                stack.push(path.clone());
            }
            all.push((path, meta.modified().unwrap()));
        }
    }
    all.sort();
    all
}

/// Each literal leaf of the ghc queries, one per line: a file that every
/// such query finds.
fn literal_lines() -> String {
    let queries: serde_json::Value =
        serde_json::from_str(include_str!("../queries/ghc.json")).unwrap();
    let literals = queries["queries"].as_array().unwrap().iter();
    let literals = literals
        .filter_map(|q| q.as_str())
        .filter(|q| !q.starts_with('/'));
    literals
        .flat_map(|q| q.split(" AND "))
        .map(|l| format!("{l}\n"))
        .collect()
}

#[test]
fn in_place_run_lists_files_only_some_rows_searched() {
    let fmgrep = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    let tools = ["rg", "git"].map(|t| Command::new(t).arg("--version").output().is_ok());
    if !fmgrep.is_file() || tools.contains(&false) {
        eprintln!("skipped: needs fmgrep, rg and git");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tree");
    std::fs::create_dir(&root).unwrap();
    let git = Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&root)
        .status();
    assert!(git.unwrap().success());
    let lines = literal_lines();
    for name in ["a.txt", "ign.txt", ".w.txt"] {
        std::fs::write(root.join(name), &lines).unwrap();
    }
    std::fs::write(root.join("p.txt"), late_nul(&lines)).unwrap();
    std::fs::write(root.join(".gitignore"), "ign.txt\n!.w.txt\n").unwrap();
    std::os::unix::fs::symlink("a.txt", root.join("link.txt")).unwrap();
    let before = snapshot(&root);

    let out = bench(
        dir.path(),
        &[("FMGREP_CORPUS_GHC", &root)],
        &["--rows", "rg,fmgrep", "--trace", "t.jsonl"],
    );
    let md = text(&out.stdout);
    assert!(out.status.success(), "{md}\n{}", text(&out.stderr));
    assert_eq!(snapshot(&root), before);
    let wants = [
        "\n- files searched: rg 3, fmgrep 2 (non-empty)\n",
        "verify: OK, 2 rows agree on 44 queries\n",
        "queries print lines from files some rows did not search (not failures):",
        "fmgrep did not search binary 1 (`p.txt`)\n",
    ];
    for want in wants {
        assert!(md.contains(want), "{want:?} not in\n{md}");
    }
}

/// `lines` and a NUL past the 64 KiB that rg reads first: rg prints those
/// lines and warns, fmgrep leaves the file out.
fn late_nul(lines: &str) -> String {
    format!("{lines}{}\0", "x\n".repeat(40_000))
}

/// An `eg` wrapping rg that prints nothing for `HscEnv`, beside an
/// `eg-indexd` that only signals readiness.
fn stand_in_eg(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let eg = r#"#!/bin/bash
args=()
for a in "$@"; do
  case $a in
    --version) echo 'elgrep (eg) 0.0 (stand-in)'; exit 0 ;;
    --bench) echo '{"ok":true,"cold_build":true,"timings_ms":{"cold_build_total":1}}'; exit 0 ;;
    --index-dir=*|--debug) ;;
    *) args+=("$a") ;;
  esac
done
[[ " ${args[*]} " == *" -e HscEnv "* ]] && exit 1
exec rg "${args[@]}"
"#;
    let daemon = "#!/bin/sh\nmkdir -p \"$2\"\necho $$ >\"$2/daemon.lock\"\n\
                  echo $$ >\"$2/startup-ready\"\nexec sleep 600\n";
    for (name, script) in [("eg", eg), ("eg-indexd", daemon)] {
        let bin = dir.join(name);
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir.join("eg")
}

#[test]
fn third_party_row_dropping_a_file_is_a_footnote_not_a_failure() {
    let fmgrep = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    if !fmgrep.is_file() || Command::new("rg").arg("--version").output().is_err() {
        eprintln!("skipped: needs fmgrep and rg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let eg = stand_in_eg(dir.path());
    let out = bench(
        dir.path(),
        &[("FMGREP_BENCH_ELGREP_BIN", &eg)],
        &[
            "--fixture",
            "--rows",
            "rg,fmgrep,elgrep",
            "--trace",
            "t.jsonl",
        ],
    );
    let (md, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{md}\n{stderr}");
    let wants = [
        "\n- elgrep: 1 of 44 queries differs from rg: `HscEnv`, 1 line missed in 1 file (`ghc.txt`)\n",
        "\nverify: OK, fmgrep rows agree with rg on 44 queries; 1 third-party difference (see notes)\n",
    ];
    for want in wants {
        assert!(md.contains(want), "{want:?} not in\n{md}");
    }
    assert!(
        stderr.ends_with("verify: OK (1 third-party difference)\n"),
        "{stderr}"
    );
    let trace = std::fs::read_to_string(dir.path().join("t.jsonl")).unwrap();
    let differs: Vec<(String, String)> = trace
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|v| v["differs"].as_array().is_some_and(|d| !d.is_empty()))
        .map(|v| (v["index_name"].to_string(), v["differs"].to_string()))
        .collect();
    let want = r#"[{"against":"rg","file":"ghc.txt","lines":0,"want":1}]"#;
    assert_eq!(differs, [(r#""elgrep""#.to_string(), want.to_string())]);
}

/// Kills the server when dropped.
struct Served(std::process::Child, String);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A git tree `dir/name` of `a.txt` and a `p.txt` with a late NUL, indexed into
/// `dir/name.idx` and served on an ephemeral port.
fn served_tree(fmgrep: &Path, dir: &Path, name: &str) -> (std::path::PathBuf, Served) {
    use std::io::BufRead;
    let root = dir.join(name);
    std::fs::create_dir(&root).unwrap();
    let git = Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&root)
        .status();
    assert!(git.unwrap().success());
    let lines = literal_lines();
    std::fs::write(root.join("a.txt"), &lines).unwrap();
    std::fs::write(root.join("p.txt"), late_nul(&lines)).unwrap();
    let index = dir.join(format!("{name}.idx"));
    let fmgrep = |args: &[&std::ffi::OsStr]| {
        let mut cmd = Command::new(fmgrep);
        cmd.args(args).env("WATCHMAN_SOCK", "/nonexistent").env(
            "XDG_CACHE_HOME",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache"),
        );
        cmd
    };
    let mut built = fmgrep(&[
        "index".as_ref(),
        root.as_ref(),
        "--output".as_ref(),
        index.as_ref(),
    ]);
    assert!(built.output().unwrap().status.success());
    let mut serve = fmgrep(&["serve".as_ref(), index.as_ref(), "--no-watch".as_ref()]);
    serve.stdin(std::process::Stdio::null());
    let mut child = serve.stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut addr = String::new();
    out.read_line(&mut addr).unwrap();
    std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
    (root, Served(child, addr.trim().to_string()))
}

fn needs_fmgrep_rg_and_git() -> Option<std::path::PathBuf> {
    let fmgrep = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    let tools = ["rg", "git"].map(|t| Command::new(t).arg("--version").output().is_ok());
    if !fmgrep.is_file() || tools.contains(&false) {
        eprintln!("skipped: needs fmgrep, rg and git");
        return None;
    }
    Some(fmgrep)
}

#[test]
fn server_rows_query_running_servers_and_leave_them_up() {
    let Some(fmgrep) = needs_fmgrep_rg_and_git() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (root, server) = served_tree(&fmgrep, dir.path(), "tree");
    let before = snapshot(&root);
    let (labelled, addr) = (format!("a={}", server.1), server.1.as_str());
    let out = bench(
        dir.path(),
        &[("FMGREP_CORPUS_GHC", &root)],
        &[
            "--rows", "rg", "--server", &labelled, "--server", addr, "--trace", "t.jsonl",
        ],
    );
    let md = text(&out.stdout);
    assert!(out.status.success(), "{md}\n{}", text(&out.stderr));
    assert_eq!(snapshot(&root), before);
    let wants = [
        "\n| fmgrep@a | - | - | - |".to_string(),
        format!("\n| fmgrep@{addr} | - | - | - |"),
        format!("\n- files searched: rg 2, fmgrep@a 1, fmgrep@{addr} 1 (non-empty)\n"),
        "verify: OK, 3 rows agree on 44 queries\n".to_string(),
        "fmgrep@a did not search binary 1 (`p.txt`)".to_string(),
    ];
    for want in &wants {
        assert!(md.contains(want), "{want:?} not in\n{md}");
    }
    let trace = std::fs::read_to_string(dir.path().join("t.jsonl")).unwrap();
    let names: std::collections::BTreeSet<String> = trace
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .map(|v| v["index_name"].as_str().unwrap().to_string())
        .collect();
    let want = [
        "fmgrep@a".to_string(),
        format!("fmgrep@{addr}"),
        "rg".into(),
    ];
    assert_eq!(names, want.into());
    let status = Command::new(&fmgrep)
        .args(["status", "--server", addr, "--json"])
        .output();
    assert!(status.unwrap().status.success());
}

#[test]
fn server_flags_that_cannot_run_exit_2() {
    let Some(fmgrep) = needs_fmgrep_rg_and_git() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (other, served) = served_tree(&fmgrep, dir.path(), "other");
    let root = dir.path().join("tree");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    let env = [("FMGREP_CORPUS_GHC", root.as_path())];
    let run = |args: &[&str]| bench(dir.path(), &env, args);
    let refused = run(&["--rows", "rg", "--server", "a=127.0.0.1:1"]);
    assert_refused(&refused, &["error: --server a=127.0.0.1:1: "]);
    let wrong = format!("b={}", served.1);
    let (other, root) = (other.canonicalize().unwrap(), root.canonicalize().unwrap());
    let fragment = format!(
        "--server {wrong}: serves {}, not {}",
        other.display(),
        root.display()
    );
    assert_refused(&run(&["--server", &wrong]), &[fragment]);
    let twice = run(&["--server", "a=h:1", "--server", "a=h:2"]);
    assert_refused(&twice, &["error: --server: two rows named fmgrep@a"]);
    let fixture = run(&["--fixture", "--server", "a=h:1"]);
    assert_refused(
        &fixture,
        &["error: --server needs the corpus, not --fixture"],
    );
}

#[test]
fn store_docs_row_searches_the_whole_corpus_from_inside_another_checkout() {
    let Some(_) = needs_fmgrep_rg_and_git() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    // No ignore file of the user's: one keeps the commit out of the index.
    let (config, xdg) = (dir.join("gitconfig"), dir.join("xdg"));
    std::fs::write(&config, "").unwrap();
    std::fs::create_dir(&xdg).unwrap();
    let env = [
        ("GIT_CONFIG_GLOBAL", config.as_path()),
        ("GIT_CONFIG_SYSTEM", config.as_path()),
        ("XDG_CONFIG_HOME", xdg.as_path()),
    ];
    let git = |at: &Path, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        let status = cmd.args(args).envs(env).status().unwrap();
        assert!(status.success(), "git {args:?}");
    };
    // The corpus at a commit, with a `sub/` of its own.
    let root = dir.join("tree");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("a.txt"), literal_lines()).unwrap();
    std::fs::write(root.join("sub/b.txt"), literal_lines()).unwrap();
    git(&dir, &["init", "-q", "tree"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "c"]);
    // The bench runs from `sub/` of another checkout.
    let cwd = dir.join("other/sub");
    std::fs::create_dir_all(&cwd).unwrap();
    git(&dir, &["init", "-q", "other"]);
    let mut env = env.to_vec();
    env.push(("FMGREP_CORPUS_GHC", root.as_path()));
    let out = bench(&cwd, &env, &["--rows", "rg,fmgrep-store-docs"]);
    let (md, stderr) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{md}\n{stderr}");
    assert!(stderr.contains("note: the index holds commit "), "{stderr}");
    let wants = [
        "\n- files searched: rg 2, fmgrep `--store-docs` 2 (non-empty)\n",
        "verify: OK, 2 rows agree on 44 queries\n",
    ];
    for want in wants {
        assert!(md.contains(want), "{want:?} not in\n{md}");
    }
}

/// A fixture run of rg, fmgrep and fmgrep-direct with a row forced to fail,
/// and its `TMPDIR`, which must end empty. None when a tool is missing.
fn forced(fail: &str) -> Option<(Output, tempfile::TempDir, tempfile::TempDir)> {
    let fmgrep = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    if !fmgrep.is_file() || Command::new("rg").arg("--version").output().is_err() {
        eprintln!("skipped: needs fmgrep and rg");
        return None;
    }
    let (dir, tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let args = [
        "--fixture",
        "--rows",
        "rg,fmgrep,fmgrep-direct",
        "--trace",
        "t.jsonl",
    ];
    let env = [
        ("TMPDIR", tmp.path()),
        ("FMGREP_BENCH_FAIL_ROW", Path::new(fail)),
    ];
    let out = bench(dir.path(), &env, &args);
    Some((out, dir, tmp))
}

/// No file left in `tmp` and no process whose command line mentions it.
fn assert_clean(tmp: &tempfile::TempDir) {
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "left in TMPDIR: {left:?}");
    let ps = Command::new("ps").args(["-Ao", "args"]).output().unwrap();
    let ps = text(&ps.stdout);
    let mention = ps
        .lines()
        .filter(|l| l.contains(tmp.path().to_str().unwrap()));
    assert_eq!(mention.count(), 0, "{ps}");
}

fn trace_lines(trace: &Path) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(trace).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn a_failed_row_is_recorded_and_the_other_rows_run() {
    let Some((out, dir, tmp)) = forced("fmgrep") else {
        return;
    };
    let trace = dir.path().join("t.jsonl");
    let (md, err) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "{md}\n{err}");
    let row = |name: &str| {
        let head = format!("\n| {name} | ");
        let at = md
            .find(&head)
            .unwrap_or_else(|| panic!("{head:?} not in\n{md}"));
        md[at + 1..].lines().next().unwrap().to_string()
    };
    let rg = row("rg");
    assert!(row("fmgrep, no server").contains(" ms |"), "{md}");
    assert!(rg.contains(" ms |"), "{md}");
    let failed = row("fmgrep");
    assert!(
        failed.starts_with("| fmgrep | failed: failed on purpose"),
        "{failed}"
    );
    assert_eq!(failed.matches('|').count(), rg.matches('|').count());
    assert!(!failed.contains(" ms "), "{failed}");
    let note = "\n- fmgrep: failed: failed on purpose (FMGREP_BENCH_FAIL_ROW)\n";
    assert!(md.contains(note), "{md}");
    assert!(
        md.contains("verify: OK, 2 rows agree on 44 queries"),
        "{md}"
    );
    assert!(
        err.contains("error: row fmgrep: failed on purpose"),
        "{err}"
    );
    assert!(
        err.trim_end().ends_with("error: 1 row failed: fmgrep"),
        "{err}"
    );
    let lines = trace_lines(&trace);
    let of = |name: &'static str| lines.iter().filter(move |v| v["index_name"] == name);
    assert_eq!(of("rg").count(), 45, "{lines:?}");
    assert_eq!(of("fmgrep-direct").count(), 45, "{lines:?}");
    let failed: Vec<_> = of("fmgrep").collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["type"], "failed");
    assert_clean(&tmp);
}

#[test]
fn an_interrupted_run_writes_what_it_has() {
    let Some((out, dir, tmp)) = forced("fmgrep:SIGTERM") else {
        return;
    };
    let trace = dir.path().join("t.jsonl");
    let (md, err) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(143), "{md}\n{err}");
    assert!(md.contains("\n| rg | - | - | - | "), "{md}");
    assert!(md.contains(" ms | "), "{md}");
    let note = "\n- fmgrep: failed: interrupted by SIGTERM\n";
    assert!(md.contains(note), "{md}");
    let note = "\n- fmgrep, no server: failed: not run: interrupted by SIGTERM\n";
    assert!(md.contains(note), "{md}");
    let lines = trace_lines(&trace);
    assert_eq!(lines.iter().filter(|v| v["index_name"] == "rg").count(), 45);
    assert_eq!(lines.iter().filter(|v| v["type"] == "failed").count(), 2);
    assert_clean(&tmp);
}

/// A serve that never prints its address must not outlast a SIGTERM.
#[test]
fn a_signal_ends_a_run_waiting_for_a_serve() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    let real = Path::new(env!("CARGO_BIN_EXE_bench")).with_file_name("fmgrep");
    if !real.is_file() || Command::new("rg").arg("--version").output().is_err() {
        eprintln!("skipped: needs fmgrep and rg");
        return;
    }
    let (dir, tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bench_bin = dir.path().join("bench");
    std::fs::copy(env!("CARGO_BIN_EXE_bench"), &bench_bin).unwrap();
    let wrapper = format!(
        "#!/bin/sh\ncase \"$1\" in serve) exec sleep 1000;; esac\nexec '{}' \"$@\"\n",
        real.display()
    );
    let script = dir.path().join("fmgrep");
    std::fs::write(&script, wrapper).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = Command::new(&bench_bin)
        .current_dir(dir.path())
        .args(["--fixture", "--rows", "fmgrep"])
        .env("TMPDIR", tmp.path())
        .env("WATCHMAN_SOCK", "/nonexistent")
        .env(
            "XDG_CACHE_HOME",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache"),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.starts_with("running fmgrep") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "bench ended early");
    }
    std::thread::sleep(std::time::Duration::from_secs(2));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if start.elapsed() > std::time::Duration::from_secs(30) {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let status = status.expect("bench ignored SIGTERM while waiting for the serve");
    assert_eq!(status.code(), Some(143));
    assert_clean(&tmp);
}
