//! Helpers that the tests of this crate and of `fmgrep` share.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::expr::Expr;
use crate::manifest::Manifest;
use crate::matching::QueryOutput;
use crate::query::QueryRequest;

/// Both index layouts: the files source, and `--store-docs`.
pub const LAYOUTS: [bool; 2] = [false, true];

pub const TWO_FILES: [(&str, &[u8]); 2] = [
    ("a.c", b"printk one\nnothing\nprintk two printk\n"),
    ("b.c", b"aaaa\ntail printk"),
];

pub fn stage_corpus(tmp: &Path, files: &[(&str, &[u8])]) -> PathBuf {
    let folder = tmp.join("corpus");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in files {
        std::fs::write(folder.join(name), bytes).unwrap();
    }
    folder
}

/// A request over `manifest` with every flag at its default.
pub fn request<'a>(
    index: &'a Path,
    manifest: &'a Manifest,
    terms: &'a [String],
    output: QueryOutput,
) -> QueryRequest<'a> {
    QueryRequest {
        index_dir: index,
        manifest,
        corpus_root: None,
        regex: false,
        mode: crate::matching::MatchMode::default(),
        terms,
        expr: None,
        output,
        filter: None,
        report_none: false,
        plans: false,
    }
}

/// `v` as JSON with every wall clock dropped, at any depth.
pub fn timeless(v: impl serde::Serialize) -> Value {
    fn scrub(v: &mut Value) {
        match v {
            Value::Object(o) => {
                o.retain(|k, _| {
                    !matches!(
                        k.as_str(),
                        "latency_us"
                            | "index_time_us"
                            | "load_us"
                            | "probe_us"
                            | "elapsed"
                            | "elapsed_total"
                    )
                });
                o.values_mut().for_each(scrub);
            }
            Value::Array(a) => a.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    let mut v = serde_json::to_value(v).unwrap();
    scrub(&mut v);
    v
}

pub fn t(s: &str) -> Expr {
    Expr::Term(s.to_owned())
}

pub fn re(s: &str) -> Expr {
    Expr::Regex(s.to_owned())
}

pub fn and(v: Vec<Expr>) -> Expr {
    Expr::And(v)
}

pub fn or(v: Vec<Expr>) -> Expr {
    Expr::Or(v)
}

/// Long before any test runs: never racy.
#[cfg(unix)]
pub const T0: std::time::SystemTime = std::time::SystemTime::UNIX_EPOCH;

#[cfg(unix)]
pub fn set_mtime(path: &Path, at: std::time::SystemTime) {
    std::fs::File::open(path).unwrap().set_modified(at).unwrap();
}

/// Every file and directory under `path` set to [`T0`], symlinks aside.
#[cfg(unix)]
pub fn backdate(path: &Path) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            backdate(&entry.unwrap().path());
        }
    }
    if !meta.is_symlink() {
        set_mtime(path, T0);
    }
}
