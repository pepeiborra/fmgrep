use super::*;

#[test]
fn a_term_is_a_pattern_and_a_slash_is_part_of_it() {
    // A pattern that is nothing but a literal counts as the literal does.
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(
            tmp.path(),
            &[("a.c", b"printk hello printk"), ("b.c", b"aaaa")],
        );
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let out = query_it(&output, false, &["/printk/", "pr[i1]ntk", "(aa)", "aa"]);
        assert_eq!(out.queries[0].term, "/printk/", "store_docs={store_docs}");
        assert_eq!(out.queries[0].total_matches, 0, "store_docs={store_docs}");
        assert_eq!(out.queries[1].total_matches, 2, "store_docs={store_docs}");
        // Non-overlapping: `(aa)` on `aaaa` is 2.
        assert_eq!(out.queries[2].total_matches, 2, "store_docs={store_docs}");
        assert_eq!(out.queries[2].docs_matched, 1, "store_docs={store_docs}");
        // A plain literal is the literal: overlapping, as the index counts.
        assert_eq!(out.queries[3].total_matches, 3, "store_docs={store_docs}");
        assert!(!out.queries[3].counts_exact);
    }
}

#[test]
fn fixed_strings_search_every_term_as_the_text_it_is() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(
            tmp.path(),
            &[("a.c", b"printk(x) a.b axb"), ("b.c", b"aaaa a+b")],
        );
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let terms = ["printk(", "a.b", "a+b", "(aa)", "a|b"];
        let fixed = query_it(&output, true, &terms);
        let totals: Vec<_> = fixed.queries.iter().map(|q| q.total_matches).collect();
        assert_eq!(totals, [1, 1, 1, 0, 0], "store_docs={store_docs}");
        // As patterns, the same terms are other searches, or errors.
        assert!(query_it_err(&output, false, &["printk("]).contains("unclosed group"));
        let regex = query_it(&output, false, &terms[1..]);
        let totals: Vec<_> = regex.queries.iter().map(|q| q.total_matches).collect();
        assert_eq!(totals, [3, 0, 2, 10], "store_docs={store_docs}");
    }
}

#[test]
fn invalid_patterns_fail_loudly_never_silent() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(tmp.path(), &[("a.c", b"printk hello")]);
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let err = query_it_err(&output, false, &["printk", "(["]);
        assert!(
            err.starts_with("error: invalid regex pattern"),
            "got: {err}"
        );
        assert!(err.contains("(["), "must name the pattern: {err}");
    }
}

#[test]
fn literal_query_needs_no_raw_bytes() {
    // Literals answer from the blobs alone, NUL terms included, so every
    // literal still answers with the docs shard renamed away.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[("a.c", b"printk hello printk"), ("b.c", b"nothing here")],
    );
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    let out = query_it(&output, false, &["printk", "missing", "hello"]);
    assert_eq!(
        [
            out.queries[0].total_matches,
            out.queries[1].total_matches,
            out.queries[2].total_matches
        ],
        [2, 0, 1]
    );
    assert_eq!(out.queries[0].docs_matched, 1);
    assert_eq!(out.num_files_indexed, 2);
    std::fs::rename(output.join(DOCS_SHARD), output.join("hidden")).unwrap();
    assert_eq!(
        query_it(&output, false, &["printk"]).queries[0].total_matches,
        2
    );
    assert_eq!(
        query_it(&output, true, &["a\0b"]).queries[0].total_matches,
        0
    );
}

#[test]
fn regex_fetches_only_unpruned_candidates() {
    // `printk` anchors doc 0 and prunes doc 1; a fully-pruned pattern needs
    // no shard at all.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[("a.c", b"printk hello printk"), ("b.c", b"nothing here")],
    );
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    let out = query_it(&output, false, &["pr[i1]ntk", "pr[i1]ntk", "missing"]);
    assert_eq!(out.queries[0].total_matches, 2);
    assert_eq!(out.queries[0].docs_matched, 1);
    assert_eq!(out.queries[1].total_matches, 2);
    assert_eq!(out.queries[2].total_matches, 0);
    std::fs::rename(output.join(DOCS_SHARD), output.join("hidden")).unwrap();
    // A fully-pruned pattern is exact with no shard; a candidate-bearing one
    // is loud.
    assert_eq!(
        query_it(&output, false, &["missing"]).queries[0].total_matches,
        0
    );
    let err = query_it_err(&output, false, &["pr[i1]ntk"]);
    assert!(
        err.contains("cannot read") && err.contains(DOCS_SHARD),
        "got: {err}"
    );
    std::fs::rename(output.join("hidden"), output.join(DOCS_SHARD)).unwrap();
    // Regex answers follow the live shard bytes: candidate reads, not blob
    // replays.
    let shard = std::fs::read(output.join(DOCS_SHARD)).unwrap();
    let mut swapped = b"zzzz zzzz zzzz zzzz".to_vec();
    swapped.extend_from_slice(b"nothing here");
    assert_eq!(swapped.len(), shard.len());
    std::fs::write(output.join(DOCS_SHARD), &swapped).unwrap();
    assert_eq!(
        query_it(&output, false, &["pr[i1]ntk"]).queries[0].total_matches,
        0,
        "regex must follow the swapped bytes"
    );
    // ...while literals stay blob-pinned.
    assert_eq!(
        query_it(&output, false, &["printk"]).queries[0].total_matches,
        2,
        "literal must stay blob-pinned"
    );
}

#[test]
fn a_plain_literal_pattern_reads_no_file() {
    // A pattern that is nothing but a literal is located as a bare term is: `-l` and the counts need no shard, where a pattern
    // with a class reads every candidate.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[("a.c", b"printk hello a.b"), ("b.c", b"nothing a.b")],
    );
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    std::fs::rename(output.join(DOCS_SHARD), output.join("hidden")).unwrap();
    for (plain, files) in [
        ("printk", "a.c\n"),
        ("a\\.b", "a.c\nb.c\n"),
        ("hello a\\.b", "a.c\n"),
    ] {
        assert_eq!(printed(&output, &["-l"], &[plain]), files);
    }
    // So is a regex leaf of an expression, whose answer is the same.
    assert_eq!(
        printed(&output, &["-l", "--expr", "/printk/ AND /a\\.b/"], &[]),
        "a.c\n"
    );
    // A class, an alternation and a metacharacter read the candidates.
    for regex in ["pr[i1]ntk", "printk|nothing", "a.b"] {
        let err = query(&output, &["-l"], &[regex]).unwrap_err();
        assert!(err.contains("cannot read"), "{regex}: {err}");
    }
    let err = query(&output, &["-l", "--expr", "/printk/ AND /pr[i1]ntk/"], &[]).unwrap_err();
    assert!(err.contains("cannot read"), "{err}");
}

#[test]
fn a_pattern_that_needs_a_nul_is_refused_as_in_rg() {
    // rg's binary detection makes a NUL impossible to match, and says so.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"abc\nfoo\n")]);
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    for pattern in ["\\x00", "a\\x00b", "[\\x00]", "\\x00*", "\\x00a|b"] {
        let err = query(&output, &["-c"], &[pattern]).unwrap_err();
        assert!(err.contains("impossible to match"), "{pattern}: {err}");
    }
    // A class loses the NUL, an alternative that can match stays.
    assert_eq!(printed(&output, &["-c"], &["a|\\x00"]), "a.c:1\n");
    assert_eq!(printed(&output, &["-c"], &["[\\x00-\\x01]"]), "");
}

#[test]
fn an_inline_flag_survives_ignore_case_and_smart_case() {
    // `(?-i)` turns -i off inside the pattern: it must not be folded again,
    // however the pattern is given.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[
            ("a.c", b"FOO BAR\nxx"),
            ("b.c", b"foo bar\nxx"),
            ("c.c", b"Foo bar\nxx"),
        ],
    );
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    for (flags, args, files) in [
        (&["-l", "-i"][..], &["(?-i)FOO"][..], "a.c\n"),
        (&["-l", "-S"], &["(?-i)foo"], "b.c\n"),
        (&["-l", "-i", "--and"], &["(?-i)FOO", "xx"], "a.c\n"),
        (&["-l", "-i", "--expr", "/(?-i)FOO/ AND xx"], &[], "a.c\n"),
        (&["-l", "-i"], &["\\((?-i)f"], ""),
    ] {
        assert_eq!(printed(&output, flags, args), files, "{flags:?} {args:?}");
    }
}

/// Files-layout and stored-docs indexes of `files`, then `a.c` made unopenable:
/// it still stats as indexed, but a fetch excludes it.
fn unreadable_files_index(tmp: &Path, files: &[(&str, &[u8])]) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = stage_corpus(tmp, files);
    let (output, shard) = (tmp.join("idx"), tmp.join("idx-shard"));
    index_it(&folder, &output, false);
    index_it(&folder, &shard, true);
    std::fs::set_permissions(folder.join("a.c"), std::fs::Permissions::from_mode(0o000)).unwrap();
    (output, shard)
}

#[test]
fn literal_pattern_counts_without_fetch() {
    let files: [(&str, &[u8]); 4] = [
        ("a.c", b"\xef\xbb\xbfprintk( x printk("),
        ("b.c", b"printk(\nprintk"),
        ("c.c", b""),
        ("d.c", b"nothing here"),
    ];
    let prepared = PreparedPattern::prepare("printk\\(").unwrap();
    let per_doc: Vec<u64> = files
        .iter()
        .map(|(_, b)| prepared.count(crate::matching::strip_bom(b)))
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    let (output, shard) = unreadable_files_index(tmp.path(), &files);
    let out = query_it(&output, false, &["printk\\("]);
    let q = &out.queries[0];
    assert_eq!(q.total_matches, per_doc.iter().sum::<u64>());
    assert_eq!(q.docs_matched, per_doc.iter().filter(|&&c| c > 0).count());
    // The pattern is a plain literal: the index's count, which is rg's here.
    assert!(q.counts_exact);
    // A stored-docs index keeps reading its live docs.shard for a pattern
    // that is more than a literal.
    std::fs::rename(shard.join(DOCS_SHARD), shard.join("hidden")).unwrap();
    assert!(query_it_err(&shard, false, &["printk\\(+"]).contains("cannot read"));
}

#[test]
fn non_literal_patterns_still_fetch() {
    let files: [(&str, &[u8]); 1] = [("a.c", "aaaa caf\u{e9} a\nb x".as_bytes())];
    let tmp = tempfile::tempdir().unwrap();
    let (output, _) = unreadable_files_index(tmp.path(), &files);
    // The only doc matches every term: a zero proves the fetch.
    for term in ["(aa)", "(caf\u{e9})", "a\nb"] {
        assert_eq!(
            query_it(&output, false, &[term]).queries[0].total_matches,
            0,
            "{term:?}"
        );
    }
    let out = query(&output, &["-i"], &["caf"]).unwrap();
    assert_eq!(out.queries[0].total_matches, 0, "-i must fetch");
}

#[test]
fn empty_docs_index_and_query_exactly() {
    // Zero-byte docs index and answer exact zeros, and coverage still
    // reports every input file.
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(
            tmp.path(),
            &[
                ("e-lead.c", b"".as_slice()),
                ("a.c", b"printk hello printk".as_slice()),
                ("e-mid.c", b"".as_slice()),
                ("b.c", b"nothing here".as_slice()),
            ],
        );
        let output = tmp.path().join("idx");
        assert_eq!(
            index_it(&folder, &output, store_docs).num_files,
            4,
            "store_docs={store_docs}"
        );
        let manifest = read_manifest(&output).unwrap();
        assert_eq!(manifest.num_docs, 4, "store_docs={store_docs}");
        // Discovery sorts by relative path: the empties land at slots 2-3.
        assert_eq!(
            lengths(&manifest.doc_ends),
            [19, 12, 0, 0],
            "store_docs={store_docs}"
        );
        assert_eq!(
            manifest.blobs,
            ["shard-00000000-00000004.bin"],
            "store_docs={store_docs}"
        );
        let out = query_it(&output, false, &["printk", "missing"]);
        assert_eq!(out.queries[0].total_matches, 2, "store_docs={store_docs}");
        assert_eq!(out.queries[0].docs_matched, 1, "store_docs={store_docs}");
        assert_eq!(out.queries[1].total_matches, 0, "store_docs={store_docs}");
        assert_eq!(out.num_files_indexed, 4, "store_docs={store_docs}");
        let out = query_it(&output, false, &["pr[i1]ntk"]);
        assert_eq!(out.queries[0].total_matches, 2, "store_docs={store_docs}");
    }
}

#[test]
fn blob_arity_skew_rejected_before_any_blob_byte() {
    // The labels must partition the docs; an inventory covering fewer is a
    // tampered index, refused before the blob shard is read.
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"hello"), ("b.c", b"bye")]);
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    crate::manifest::rewrite(&output, |m| {
        m.blobs = vec!["shard-00000000-00000001.bin".into()];
        m.blob_lens = vec![5];
    });
    // Lengths kept lockstep with the shard, so the coverage is what refuses.
    std::fs::write(output.join(BLOBS_SHARD), b"hello").unwrap();
    let err = query_it_err(&output, false, &["hello"]);
    assert!(err.contains("tampered"), "got: {err}");
    assert!(err.contains("1 blob(s)"), "got: {err}");
}

#[test]
fn unsupported_format_rejected_at_query() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"printk hello")]);
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    crate::manifest::patch(&output, 8, &12u32.to_le_bytes());
    let err = query_it_err(&output, false, &["printk"]);
    assert!(err.contains("unsupported manifest format 12"), "got: {err}");
}

#[test]
fn a_changed_num_docs_is_refused_at_open() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"hello")]);
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    crate::manifest::patch(&output, 16, &7u64.to_le_bytes());
    let err = query_it_err(&output, false, &["hello"]);
    assert!(err.contains("manifest.bin is truncated"), "got: {err}");
}

#[test]
fn old_format_manifest_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("manifest.json"),
        serde_json::to_string(&serde_json::json!({
            "format": 1,
            "engine": "fmgrep", "store_docs": true,
            "index_name": "fmgrep", "num_docs": 0, "num_files_indexed": 0,
            "num_bytes": 0, "bom_bytes": 0, "index_size_bytes": 0,
            "build_time_us": 0, "files": [], "blobs": [], "doc_lens": [],
            "blob_lens": [],
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(tmp.path().join(BLOBS_SHARD), b"").unwrap();
    let err = query_it_err(tmp.path(), false, &["printk"]);
    assert!(
        err.contains("unsupported manifest format 1 in")
            && err.contains("manifest.json (want 10); re-run `index`"),
        "got: {err}"
    );
}

#[test]
fn counts_exact_marks_only_rg_exact_terms() {
    // Counts mode reports FM document-wide numbers; the flag says when they
    // are also rg's.
    let want = [
        ("printk", true),
        ("aa", false),
        ("pr[i1]ntk", false),
        ("a\nb", false),
    ];
    let terms: Vec<&str> = want.iter().map(|&(t, _)| t).collect();
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(tmp.path(), &[("a.c", b"printk\naaaa")]);
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let out = query_it(&output, false, &terms);
        for (i, &(term, exact)) in want.iter().enumerate() {
            assert_eq!(out.queries[i].term, term, "store_docs={store_docs}");
            assert_eq!(
                out.queries[i].counts_exact, exact,
                "store_docs={store_docs} term={term:?}"
            );
        }
    }
}

#[test]
fn batch_drive_matches_per_term_answers() {
    // One probe pass must answer what a per-term scan of the corpus gives,
    // for both blob arities and a mixed literal/regex run.
    let files: [(&str, &[u8]); 3] = [
        ("a.c", b"printk hello printk"),
        ("b.c", b"aaaa"),
        ("c.c", b"tail printk"),
    ];
    let want = [
        ("printk", 3u64, 2usize),
        ("pr[i1]ntk", 3, 2),
        // Literals count overlapping, regexes do not; a pattern that is
        // nothing but a literal is one.
        ("aa", 3, 1),
        ("aa", 3, 1),
        ("(aa)", 2, 1),
        ("no|tail", 1, 1),
        ("missing", 0, 0),
    ];
    let terms: Vec<&str> = want.iter().map(|&(t, _, _)| t).collect();
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(tmp.path(), &files);
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let out = query_it(&output, false, &terms);
        for (i, &(term, total, docs)) in want.iter().enumerate() {
            assert_eq!(out.queries[i].term, term, "store_docs={store_docs}");
            assert_eq!(
                out.queries[i].total_matches, total,
                "store_docs={store_docs} {term}"
            );
            assert_eq!(
                out.queries[i].docs_matched, docs,
                "store_docs={store_docs} {term}"
            );
        }
    }
}

#[test]
fn ignore_case_runs_every_term_as_a_pattern() {
    // `-i` turns a bare term into the escaped pattern of itself, so counts
    // come from the regex over fetched candidates, never from a literal
    // probe — and the metachars of a bare term stay literal.
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(
            tmp.path(),
            &[("a.c", b"HscEnv and hscenv\n"), ("b.c", b"HSCENVX h.c\n")],
        );
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        let out = query(&output, &["-i", "-F"], &["hscenv", "h.c"]).unwrap();
        assert_eq!(out.queries[0].total_matches, 3, "store_docs={store_docs}");
        assert_eq!(out.queries[0].docs_matched, 2, "store_docs={store_docs}");
        // `.` stays literal, so `h.c` matches the text `h.c` only.
        assert_eq!(out.queries[1].total_matches, 1, "store_docs={store_docs}");
        // Counts under `-i` are the regex's, never the FM-index's literal
        // ones.
        assert!(!out.queries[0].counts_exact, "store_docs={store_docs}");
    }
}

/// The empty pattern matches every line, as in rg, with or without `-F` or
/// `-i`: every file is a candidate, and an empty file holds no line.
#[test]
fn the_empty_pattern_matches_every_line() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let folder = stage_corpus(
            tmp.path(),
            &[("a.c", b"HscEnv\nx\n\ny"), ("b.c", b"z\n"), ("c.c", b"")],
        );
        let output = tmp.path().join("idx");
        index_it(&folder, &output, store_docs);
        for flags in [&[][..], &["-F"], &["-i"], &["-i", "-F"]] {
            let at = |extra: &[&str]| printed(&output, &[flags, extra].concat(), &[""]);
            assert_eq!(at(&["-c"]), "a.c:4\nb.c:1\n", "{flags:?}");
            assert_eq!(at(&["-l"]), "a.c\nb.c\n", "{flags:?}");
            assert_eq!(
                at(&["--no-heading", "-N"]),
                "a.c:HscEnv\na.c:x\na.c:\na.c:y\nb.c:z\n",
                "{flags:?}"
            );
            // In an expression it matches every file, too.
            let both = [flags, &["-l", "--and"][..]].concat();
            assert_eq!(printed(&output, &both, &["", "HscEnv"]), "a.c\n");
            let either = [flags, &["-l", "--or"][..]].concat();
            assert_eq!(printed(&output, &either, &["", "zzz"]), "a.c\nb.c\n");
            let counted = query(&output, flags, &[""]).unwrap();
            assert_eq!(
                (
                    counted.queries[0].total_matches,
                    counted.queries[0].docs_matched
                ),
                (5, 2),
                "{flags:?}"
            );
            assert!(!counted.queries[0].counts_exact, "{flags:?}");
        }
    }
}

/// A files-layout index over two docs; the corpus folder and index dir.
fn files_index(tmp: &Path) -> (PathBuf, PathBuf) {
    let folder = stage_corpus(
        tmp,
        &[("a.c", b"printk hello printk"), ("b.c", b"nothing here")],
    );
    let output = tmp.join("idx");
    index_it(&folder, &output, false);
    (folder, output)
}

fn totals(r: &OutputReport) -> Vec<(u64, usize, bool)> {
    r.queries
        .iter()
        .map(|q| (q.total_matches, q.docs_matched, q.counts_exact))
        .collect()
}

#[test]
fn stale_doc_counts_its_current_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    std::fs::write(folder.join("a.c"), b"printk changed\nprintk printk\n").unwrap();
    for (exact, term) in [(true, "printk"), (false, "pr[i1]ntk")] {
        assert_eq!(
            totals(&query_it(&output, false, &[term])),
            [(3, 1, exact)],
            "{term}"
        );
    }
    assert_eq!(printed(&output, &["-c"], &["printk"]), "a.c:2\n");
    assert_eq!(printed(&output, &["-c"], &["pr[i1]ntk"]), "a.c:2\n");
}

#[test]
fn stale_doc_outside_the_indexed_answer_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    std::fs::write(folder.join("b.c"), b"nothing here, printk now").unwrap();
    assert_eq!(
        totals(&query_it(&output, false, &["printk", "missing"])),
        [(3, 2, true), (0, 0, true)]
    );
    assert_eq!(
        totals(&query_it(&output, false, &["pr[i1]ntk"])),
        [(3, 2, false)]
    );
}

#[test]
fn missing_doc_is_excluded_from_every_term() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    std::fs::remove_file(folder.join("a.c")).unwrap();
    let out = query_it(&output, false, &["printk", "pr[i1]ntk", "here"]);
    assert_eq!(totals(&out), [(0, 0, true), (0, 0, false), (1, 1, true)]);
    assert_eq!(printed(&output, &["-l"], &["[a-z]+"]), "b.c\n");
}

/// `stale` answers `terms`, and prints each of `printed_terms`, as `fresh`
/// does: through watchman when this thread asks it, then through the stat
/// pass.
pub(super) fn answers_like(stale: &Path, fresh: &Path, terms: &[&str], printed_terms: &[&str]) {
    let asked = ASK_FROM.get();
    for knob in [asked, None] {
        ASK_FROM.set(knob);
        assert_eq!(
            totals(&query_it(stale, false, terms)),
            totals(&query_it(fresh, false, terms)),
            "{knob:?}"
        );
        for flags in [
            &["-c"][..],
            &["--count-matches"],
            &["-l"],
            &["--matches"],
            &["-o", "-C", "1"],
        ] {
            for term in printed_terms {
                assert_eq!(
                    printed(stale, flags, &[term]),
                    printed(fresh, flags, &[term]),
                    "{knob:?} {flags:?} {term}"
                );
            }
        }
    }
    ASK_FROM.set(asked);
}

#[test]
fn stale_tree_answers_like_a_fresh_index() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[
            ("a.c", b"printk one\nprintk two\n"),
            ("b.c", b"nothing\n"),
            ("c.c", b"aaaa printk\n"),
            ("d.c", b"printk gone\n"),
            ("e.c", b"printk kept\naaa\n"),
        ],
    );
    let stale = tmp.path().join("idx");
    index_it(&folder, &stale, false);
    std::fs::write(folder.join("a.c"), b"printk one\nprintk printk\nprintk\n").unwrap();
    std::fs::write(folder.join("b.c"), b"nothing\nnow printk, aa\n").unwrap();
    std::fs::write(folder.join("c.c"), b"").unwrap();
    std::fs::remove_file(folder.join("d.c")).unwrap();
    let fresh = tmp.path().join("fresh");
    index_it(&folder, &fresh, false);
    let terms = ["printk", "pr[i1]ntk", "aa", "a+"];
    answers_like(&stale, &fresh, &terms, &["printk", "pr[i1]ntk", "aa"]);
}

#[test]
fn added_tree_answers_like_a_fresh_index() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[
            ("a.c", b"printk one\n"),
            ("c.c", b"aaaa printk\n"),
            ("d.c", b"printk gone\n"),
            ("e.c", b"printk kept\naaa\n"),
        ],
    );
    let stale = tmp.path().join("idx");
    index_it(&folder, &stale, false);
    std::fs::write(folder.join("b.c"), b"printk added\nprintk printk aa\n").unwrap();
    std::fs::create_dir_all(folder.join("new/deep")).unwrap();
    std::fs::write(folder.join("new/deep/n.c"), b"deep printk\n").unwrap();
    std::fs::write(folder.join("bin.dat"), b"printk\0").unwrap();
    std::fs::write(folder.join("gone.c"), b"printk\n").unwrap();
    std::fs::remove_file(folder.join("gone.c")).unwrap();
    std::fs::remove_file(folder.join("d.c")).unwrap();
    std::fs::write(folder.join("d.c"), b"back printk printk\n").unwrap();
    let fresh = tmp.path().join("fresh");
    index_it(&folder, &fresh, false);
    let terms = ["printk", "pr[i1]ntk", "aa", "a+", "deep"];
    answers_like(&stale, &fresh, &terms, &["printk", "pr[i1]ntk", "aa"]);
    assert_eq!(
        printed(&stale, &["-l"], &["printk"]),
        "a.c\nb.c\nc.c\nd.c\ne.c\nnew/deep/n.c\n"
    );
}

#[cfg(unix)]
#[test]
fn pruned_added_tree_answers_like_a_fresh_index() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("corpus");
    let put = |root: &Path, rel: &str, bytes: &[u8]| {
        std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
        std::fs::write(root.join(rel), bytes).unwrap();
    };
    for (rel, bytes) in [
        ("a.c", &b"printk one\n"[..]),
        ("d.c", b"printk gone\n"),
        ("kb/k.dat", b"printk\0binary"),
        ("mw/m.c", b"printk moved\n"),
        ("sub/c.c", b"aaaa printk\n"),
        ("tb.c", b"printk text\n"),
    ] {
        put(&folder, rel, bytes);
    }
    let tree = tmp.path().join("tree");
    put(&tree, "t/deep/x.c", b"deep printk\n");
    put(&tree, "t/y.c", b"printk aa\n");
    backdate(&folder);
    backdate(&tree);
    let stale = tmp.path().join("idx");
    index_it(&folder, &stale, false);
    let recorded = crate::source::Recorded::open(&stale).unwrap();
    assert!(recorded.is_some_and(|r| r.is_dir("kb").unwrap()));
    put(&folder, "sub/new.c", b"printk new\n");
    put(&folder, "b.c", b"printk added\nprintk printk aa\n");
    put(&folder, "new/deep/n.c", b"deep printk\n");
    std::fs::rename(tree.join("t"), folder.join("sub/t")).unwrap();
    std::fs::write(folder.join("kb/k.dat"), b"printk text now\n").unwrap();
    set_mtime(&folder.join("kb"), T0 + std::time::Duration::from_secs(1));
    std::fs::write(folder.join("tb.c"), b"printk\0now binary").unwrap();
    std::fs::rename(folder.join("mw"), folder.join("mv2")).unwrap();
    put(&folder, "gone.c", b"printk\n");
    std::fs::remove_file(folder.join("gone.c")).unwrap();
    std::fs::remove_file(folder.join("d.c")).unwrap();
    let want = "a.c\nb.c\nkb/k.dat\nmv2/m.c\nnew/deep/n.c\nsub/c.c\nsub/new.c\nsub/t/deep/x.c\nsub/t/y.c\n";
    let got = printed(&stale, &["-l"], &["printk"]);
    assert_eq!(got, want, "kb/k.dat, turned text, is found");
    std::fs::write(folder.join("kb/k.dat"), b"printk\0binary").unwrap();
    let fresh = tmp.path().join("fresh");
    index_it(&folder, &fresh, false);
    let terms = ["printk", "pr[i1]ntk", "aa", "a+", "deep"];
    let printed_terms = ["printk", "pr[i1]ntk", "aa", "deep", "now"];
    answers_like(&stale, &fresh, &terms, &printed_terms);
}

#[test]
fn search_follows_ignore_files_and_their_edits() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("corpus/ig")).unwrap();
    std::fs::create_dir_all(tmp.path().join("corpus/sub")).unwrap();
    let folder = stage_corpus(
        tmp.path(),
        &[
            (".ignore", b"*.gen\nig/\n"),
            ("a.c", b"printk\n"),
            ("b.c", b"printk soon ignored\n"),
            ("s.gen", b"printk generated\n"),
            ("ig/x.c", b"printk in an ignored dir\n"),
            ("sub/.ignore", b"y.c\n"),
            ("sub/y.c", b"printk\n"),
            ("sub/z.c", b"printk\n"),
        ],
    );
    let output = tmp.path().join("idx");
    index_it(&folder, &output, false);
    assert_eq!(
        printed(&output, &["-l"], &["printk"]),
        "a.c\nb.c\nsub/z.c\n"
    );
    std::fs::write(folder.join(".ignore"), b"b.c\nig/\n").unwrap();
    std::fs::write(folder.join("sub/.ignore"), b"z.c\n").unwrap();
    let want = "a.c\ns.gen\nsub/y.c\n";
    assert_eq!(printed(&output, &["-l"], &["printk"]), want);
    let fresh = tmp.path().join("fresh");
    index_it(&folder, &fresh, false);
    answers_like(&output, &fresh, &["printk", "generated"], &["printk"]);
}

#[test]
fn walk_record_missing_falls_back_and_malformed_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    std::fs::create_dir(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub/x.c"), b"printk added").unwrap();
    std::fs::remove_file(output.join("dirs.stamps")).unwrap();
    assert_eq!(printed(&output, &["-l"], &["printk"]), "a.c\nsub/x.c\n");
    // The layout of an earlier index is not read: the tree is walked.
    std::fs::write(output.join("dirs.stamps"), b"fmdirs\0\x01\x01").unwrap();
    assert_eq!(printed(&output, &["-l"], &["printk"]), "a.c\nsub/x.c\n");
    std::fs::write(output.join("dirs.stamps"), b"fmdirs\0\x02\x01").unwrap();
    let err = query_it_err(&output, false, &["printk"]);
    assert!(
        err.contains("dirs.stamps") && err.contains("tampered"),
        "got: {err}"
    );
}

#[test]
fn index_dir_under_root_is_not_an_added_file() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"printk\n")]);
    let output = folder.join("idx");
    index_it(&folder, &output, false);
    let got = totals(&query_it(&output, false, &["corpus_root", "printk"]));
    assert_eq!(got.iter().map(|t| t.1).collect::<Vec<_>>(), [0, 1]);
}

#[test]
fn files_index_answers_like_the_stored_docs_index() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    let shard = tmp.path().join("idx-shard");
    index_it(&folder, &shard, true);
    let terms = ["printk", "pr[i1]ntk", "no|tail", "missing"];
    let counts = |r: OutputReport| {
        r.queries
            .iter()
            .map(|q| (q.total_matches, q.docs_matched))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        counts(query_it(&output, false, &terms)),
        counts(query_it(&shard, false, &terms))
    );
    let blobs = |dir: &Path| std::fs::read(dir.join(BLOBS_SHARD)).unwrap();
    assert_eq!(blobs(&output), blobs(&shard));
}

#[test]
fn moved_tree_answers_through_its_dotdir() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    index_it(&folder, &folder.join(INDEX_DIR), false);
    let moved = tmp.path().join("moved");
    std::fs::rename(&folder, &moved).unwrap();
    let err = query_it_err(&output, false, &["pr[i1]ntk"]);
    assert!(
        err.contains("is not a directory") && err.contains("fmgrep index"),
        "got: {err}"
    );
    for start in [moved.join(INDEX_DIR), moved.clone()] {
        let out = query_it(&start, false, &["pr[i1]ntk"]);
        assert_eq!(out.queries[0].total_matches, 2, "{}", start.display());
    }
}

#[test]
fn moved_stored_docs_index_needs_no_root() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"printk")]);
    index_it(&folder, &folder.join(INDEX_DIR), true);
    let moved = tmp.path().join("moved");
    std::fs::rename(&folder, &moved).unwrap();
    let out = query_it(&moved, false, &["printk"]);
    assert_eq!(out.queries[0].total_matches, 1);
}

#[test]
fn missing_corpus_root_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (folder, output) = files_index(tmp.path());
    std::fs::remove_dir_all(&folder).unwrap();
    let err = query_it_err(&output, false, &["printk"]);
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("corpus");
    assert!(err.contains(&root.display().to_string()), "got: {err}");
    std::fs::remove_file(output.join(crate::source::DOCS_STAMPS)).unwrap();
    let err = query_it_err(&output, false, &["printk"]);
    assert!(
        err.contains("cannot read") && err.contains("docs.stamps"),
        "got: {err}"
    );
}

/// A class is no literal, even when it holds one character: `[a--A]` is the
/// letter `a` as written, and no letter under -i, where both sides fold to
/// one set. The answer follows the regex, whatever the shortcut would say.
#[test]
fn a_class_that_is_one_letter_as_written_is_a_regex_under_i() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = stage_corpus(tmp.path(), &[("a.c", b"a\n"), ("b.c", b"A\n")]);
    let output = tmp.path().join("idx");
    index_it(&folder, &output, true);
    assert_eq!(printed(&output, &["-l", "--regex"], &["[a--A]"]), "a.c\n");
    for class in ["[a--A]", "[^\\x00-\\x60\\x62-\\x{10FFFF}]"] {
        assert_eq!(printed(&output, &["-l", "-i", "--regex"], &[class]), "");
        let expr = format!("/{class}/");
        assert_eq!(printed(&output, &["-l", "-i", "--expr", &expr], &[]), "");
    }
}
