use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cli::{Outcome, dispatch, dispatch_to};
use crate::manifest::{BLOBS_SHARD, DOCS_SHARD, Manifest, read_manifest, shard_offsets};
use crate::matching::{DocSearch, MatchMode, QueryOutput, matcher};
use crate::wire::{IndexSummary, OutputReport};
pub(crate) use fmgrep_index::testing::{
    LAYOUTS, TWO_FILES, and, or, re, request, stage_corpus, t, timeless,
};
#[cfg(unix)]
pub(crate) use fmgrep_index::testing::{T0, backdate, set_mtime};

/// [`TWO_FILES`] in `tmp/corpus`, indexed at `tmp/idx-<store_docs>`.
pub(crate) fn staged(tmp: &Path, store_docs: bool) -> PathBuf {
    let folder = stage_corpus(tmp, &TWO_FILES);
    let output = tmp.join(format!("idx-{store_docs}"));
    index_it(&folder, &output, store_docs);
    output
}

pub(crate) fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// Whether `flags` combine several patterns into one expression.
fn combines(flags: &[&str]) -> bool {
    flags.iter().any(|f| matches!(*f, "--and" | "--or"))
}

/// The PATTERNs of `terms`, then its PATHs: the trailing words that name a
/// file or directory, but not the first word.
pub(crate) fn patterns_and_paths<'a>(terms: &'a [&'a str]) -> (&'a [&'a str], &'a [&'a str]) {
    let paths = (terms.iter().skip(1).rev())
        .take_while(|t| **t == "-" || Path::new(t).exists())
        .count();
    terms.split_at(terms.len() - paths)
}

/// `head flags [-- pattern PATH...]`: the command line has one PATTERN. With
/// `--and` or `--or`, each of the patterns of `terms` is an `-e` PATTERN.
pub(crate) fn words(head: &[&str], flags: &[&str], terms: &[&str]) -> Vec<String> {
    let mut words = argv(&[head, flags].concat());
    let (patterns, paths) = patterns_and_paths(terms);
    match patterns {
        [] => {}
        _ if combines(flags) => {
            for t in patterns {
                words.extend(argv(&["-e", t]));
            }
            words.push("--".into());
        }
        [_] => words.push("--".into()),
        _ => panic!("one search has one PATTERN: {patterns:?}"),
    }
    if combines(flags) {
        words.extend(argv(paths));
    } else {
        words.extend(argv(patterns));
        words.extend(argv(paths));
    }
    words
}

/// What `words` prints, or the refusal.
pub(crate) fn output(words: &[String], tty: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    dispatch_to(words, &mut &b""[..], &mut out, tty)?;
    Ok(out)
}

/// What `--index <index> <flags> -- <terms>` prints.
pub(crate) fn printed(index: &Path, flags: &[&str], terms: &[&str]) -> String {
    let words = words(&["--index", &index.display().to_string()], flags, terms);
    let out = output(&words, false).unwrap_or_else(|e| panic!("{words:?}: {e}"));
    String::from_utf8(out).unwrap()
}

/// The report of `--index <index> <flags> -- <terms>`. A search of the
/// command line has one PATTERN, or one expression: several `terms` that
/// `flags` do not combine are searched one after the other, and their
/// queries reported in turn, as a request of several terms reports them.
pub(crate) fn query(index: &Path, flags: &[&str], terms: &[&str]) -> Result<OutputReport, String> {
    let (patterns, paths) = patterns_and_paths(terms);
    if patterns.len() > 1 && !combines(flags) {
        let mut all: Option<OutputReport> = None;
        for pattern in patterns {
            let report = query(index, flags, &[&[*pattern], paths].concat())?;
            match &mut all {
                None => all = Some(report),
                Some(all) => all.queries.extend(report.queries),
            }
        }
        return Ok(all.expect("several terms"));
    }
    let index = index.display().to_string();
    match dispatch(words(&["--index", &index], flags, terms))? {
        Outcome::Query(r) => Ok(r),
        _ => panic!("expected a query report"),
    }
}

fn fixed_flag(fixed: bool) -> &'static [&'static str] {
    if fixed { &["-F"] } else { &[] }
}

pub(crate) fn query_it(index: &Path, fixed: bool, terms: &[&str]) -> OutputReport {
    query(index, fixed_flag(fixed), terms).unwrap()
}

pub(crate) fn query_it_err(index: &Path, fixed: bool, terms: &[&str]) -> String {
    match query(index, fixed_flag(fixed), terms) {
        Err(e) => e,
        Ok(_) => panic!("query must fail for {terms:?}"),
    }
}

/// `index <folder> [--output PATH]` in the `store_docs` layout.
pub(crate) fn index_words(folder: &Path, output: Option<&Path>, store_docs: bool) -> Vec<String> {
    let mut words = argv(&["index", &folder.display().to_string()]);
    if let Some(output) = output {
        words.extend(argv(&["--output", &output.display().to_string()]));
    }
    if store_docs {
        words.push("--store-docs".into());
    }
    words
}

pub(crate) fn index_it(folder: &Path, output: &Path, store_docs: bool) -> IndexSummary {
    match dispatch(index_words(folder, Some(output), store_docs)).unwrap() {
        Outcome::Index(s) => s,
        _ => panic!("expected an index summary"),
    }
}

/// The byte length of each document of `ends`.
pub(crate) fn lengths(ends: &crate::manifest::EndTable) -> Vec<u64> {
    (0..ends.len()).map(|id| ends.length(id).unwrap()).collect()
}

pub(crate) fn slice(bytes: &[u8], lens: &[u64]) -> Vec<Vec<u8>> {
    let offsets = shard_offsets(lens).unwrap();
    (0..lens.len())
        .map(|i| bytes[offsets[i] as usize..offsets[i + 1] as usize].to_vec())
        .collect()
}

/// Manifest, per-doc bytes sliced out of `docs.shard`, per-slot blobs sliced
/// out of `blobs.shard`. Stored-docs layout only.
pub(crate) fn read_back(dir: &Path) -> (Manifest, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let manifest = read_manifest(dir).unwrap();
    let read = |f: &str| std::fs::read(dir.join(f)).unwrap();
    let docs = slice(&read(DOCS_SHARD), &lengths(&manifest.doc_ends));
    let blobs = slice(&read(BLOBS_SHARD), &manifest.blob_lens);
    (manifest, docs, blobs)
}

/// [`timeless`] per JSON line.
pub(crate) fn timeless_lines(out: &str) -> Vec<Value> {
    out.lines()
        .map(|l| timeless(serde_json::from_str::<Value>(l).unwrap()))
        .collect()
}

/// `out` with its JSON lines' wall clocks dropped, if `flags` ask for JSON.
pub(crate) fn untimed(flags: &[&str], out: &str) -> String {
    if flags.contains(&"--json") {
        format!("{:?}", timeless_lines(out))
    } else {
        out.to_owned()
    }
}

/// `term`'s search: a pattern, as on the CLI.
pub(crate) fn search(term: &str, output: QueryOutput, mode: MatchMode) -> DocSearch {
    let m = matcher("", Some(term), mode);
    DocSearch::new(m.unwrap().unwrap(), output, mode)
}
