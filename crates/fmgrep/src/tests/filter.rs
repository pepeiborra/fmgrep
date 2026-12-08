//! `-g`, `--iglob` and PATHs: a filtered search prints what a search of an
//! index over the kept files alone prints.

use super::*;

pub(crate) const FILES: [(&str, &[u8]); 5] = [
    ("a.c", b"printk one\nalpha\n"),
    ("b.h", b"printk two\n"),
    ("sub/c.c", b"first\nprintk three alpha\n"),
    ("sub/d.h", b"alpha printk\n"),
    ("z.c", b"printk four alpha\n"),
];

const FILTER: [&str; 4] = ["-g", "*.c", "-g", "!z.c"];
const KEPT: [usize; 2] = [0, 2];

/// `files` in `tmp/name`, indexed into its `.fmgrep`; returns the tree.
pub(crate) fn dotted_tree(
    tmp: &Path,
    name: &str,
    files: &[(&str, &[u8])],
    store_docs: bool,
) -> PathBuf {
    let folder = tmp.join(name);
    for (f, bytes) in files {
        let path = folder.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    index_it(&folder, &folder.join(INDEX_DIR), store_docs);
    std::fs::canonicalize(folder).unwrap()
}

/// [`FILES`] and its [`KEPT`] files alone.
fn trees(tmp: &Path, store_docs: bool) -> (PathBuf, PathBuf) {
    let kept: Vec<_> = KEPT.iter().map(|&i| FILES[i]).collect();
    (
        dotted_tree(tmp, "all", &FILES, store_docs),
        dotted_tree(tmp, "kept", &kept, store_docs),
    )
}

/// `out` without what covers the whole index: rg's summary event, the
/// report's index fields and wall clocks.
fn comparable(flags: &[&str], out: &str) -> String {
    if !flags.contains(&"--json") {
        return out.to_owned();
    }
    let lines: Vec<_> = timeless_lines(out)
        .into_iter()
        .filter(|v| v["type"] != "summary")
        .map(|v| match v.get("queries") {
            Some(q) => q.clone(),
            None => v,
        })
        .collect();
    format!("{lines:?}")
}

fn same(all: &Path, kept: &Path, filter: &[&str], flags: &[&str], terms: &[&str]) {
    let got = printed(all, &[filter, flags].concat(), terms);
    let want = printed(kept, flags, terms);
    assert_eq!(
        comparable(flags, &got),
        comparable(flags, &want),
        "{filter:?} {flags:?} {terms:?}"
    );
}

const MODES: [&[&str]; 10] = [
    &[],
    &["-l"],
    &["-c"],
    &["--count-matches"],
    &["-o"],
    &["-C", "1"],
    &["-i", "--no-heading"],
    &["--json", "--matches"],
    &["--json", "--approx-counts"],
    &["--json"],
];

#[test]
fn every_mode_sees_only_filtered_documents() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, kept) = trees(tmp.path(), store_docs);
        for flags in MODES {
            for terms in [&["printk"][..], &["al[a-z]ha"], &["^"]] {
                same(&all, &kept, &FILTER, flags, terms);
            }
            let either = [flags, &["--or"]].concat();
            same(&all, &kept, &FILTER, &either, &["printk", "alpha"]);
        }
        for flags in [
            &["--iglob", "*.C", "--iglob", "!Z.C"][..],
            &["-g", "!*.h", "-g", "!/z.*"],
        ] {
            same(&all, &kept, flags, &["-l"], &["printk"]);
        }
    }
}

#[test]
fn a_regex_without_candidates_reads_only_kept_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), true);
    // z.c, the last document, cut off the shard: reading it fails.
    let index = all.join(INDEX_DIR);
    let manifest = read_manifest(&index).unwrap();
    let offsets = crate::manifest::shard_offsets(&manifest.doc_lens).unwrap();
    let shard = std::fs::OpenOptions::new()
        .write(true)
        .open(index.join(DOCS_SHARD))
        .unwrap();
    shard.set_len(offsets[manifest.files.len() - 1]).unwrap();
    assert_eq!(
        printed(&all, &[&FILTER[..], &["-c"]].concat(), &["^"]),
        "a.c:2\nsub/c.c:2\n"
    );
    assert!(query(&all, &["-c"], &["^"]).is_err());
}

#[cfg(unix)]
#[test]
fn stale_and_added_files_are_filtered() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), false);
    std::fs::write(all.join("a.c"), "printk changed\n").unwrap();
    std::fs::write(all.join("b.h"), "printk changed\n").unwrap();
    std::fs::create_dir_all(all.join("new")).unwrap();
    std::fs::write(all.join("new/n.c"), "printk added\n").unwrap();
    std::fs::write(all.join("new/n.h"), "printk added\n").unwrap();
    for flags in [&[][..], &["-F"]] {
        assert_eq!(
            printed(&all, &[&FILTER[..], flags, &["-l"]].concat(), &["printk"]),
            "a.c\nnew/n.c\nsub/c.c\n",
            "{flags:?}"
        );
    }
    let counts = query(
        &all,
        &[&FILTER[..], &["--approx-counts"]].concat(),
        &["printk"],
    )
    .unwrap();
    assert_eq!(counts.queries[0].total_matches, 3);
}

#[test]
fn expressions_are_filtered() {
    for (store_docs, band) in [(false, None), (true, None), (false, Some((0.0, 0.0)))] {
        crate::tests::BAND.set(band);
        let tmp = tempfile::tempdir().unwrap();
        let (all, kept) = trees(tmp.path(), store_docs);
        for expr in [
            "printk AND alpha",
            "one OR /al[a-z]ha/",
            "printk AND (alpha OR first)",
        ] {
            for flags in [&[][..], &["-l"], &["-c"], &["--json", "--approx-counts"]] {
                same(
                    &all,
                    &kept,
                    &FILTER,
                    &[flags, &["--expr", expr]].concat(),
                    &[],
                );
            }
        }
        same(&all, &kept, &FILTER, &["--and"], &["printk", "alpha"]);
        crate::tests::BAND.set(None);
    }
}

#[test]
fn a_filter_excluding_every_file_is_an_error_without_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), false);
    let none = "error: no files were searched: the globs exclude every file";
    for (flags, terms) in [
        (&["-g", "*.zz"][..], &["printk"][..]),
        (&["-g", "!*", "--expr", "printk"], &[]),
    ] {
        assert_eq!(query(&all, flags, terms).err().unwrap(), none, "{flags:?}");
    }
    let sub = all.join("sub").display().to_string();
    let r = query(&all, &["-g", "*.zz"], &["printk", &sub]).unwrap();
    assert_eq!(r.queries[0].total_matches, 0);
    let r = query(&all, &["-g", "*.c"], &["missing"]).unwrap();
    assert_eq!(r.queries[0].total_matches, 0);
}

#[test]
fn gone_files_are_not_searched() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), false);
    std::fs::remove_file(all.join("z.c")).unwrap();
    assert_eq!(
        query(&all, &["-g", "z.c"], &["printk"]).err().unwrap(),
        "error: no files were searched: the globs exclude every file"
    );
}

#[test]
fn absolute_paths_print_as_typed() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, _) = trees(tmp.path(), store_docs);
        let at = |p: &str| all.join(p).display().to_string();
        let lists = |flags: &[&str], paths: &[String]| {
            let terms: Vec<&str> = ["printk"]
                .into_iter()
                .chain(paths.iter().map(String::as_str))
                .collect();
            printed(&all, &[flags, &["-l"]].concat(), &terms)
        };
        let lines = |paths: &[&str]| paths.iter().map(|p| at(p) + "\n").collect::<String>();
        assert_eq!(lists(&[], &[at("sub")]), lines(&["sub/c.c", "sub/d.h"]));
        assert_eq!(
            lists(&["-g", "!*.h"], &[at("sub"), at("b.h")]),
            lines(&["b.h", "sub/c.c"])
        );
        assert_eq!(
            lists(&["-g", "!sub"], &[at("sub")]),
            lines(&["sub/c.c", "sub/d.h"])
        );
        assert_eq!(
            lists(&[], &[at(".")]),
            lines(&["./a.c", "./b.h", "./sub/c.c", "./sub/d.h", "./z.c"])
        );
        let expr = printed(&all, &["-l", "--expr", "alpha", &at("sub")], &[]);
        assert_eq!(expr, lines(&["sub/c.c", "sub/d.h"]));
    }
}

/// A PATH that exists and holds no file of the index, nor an added one, is
/// named in the report: rg searches it, an index cannot.
#[cfg(unix)]
#[test]
fn a_path_that_holds_no_indexed_file_is_named() {
    let said = |path: &str| {
        format!(
            "error: {path}: not in the index (hidden, ignored, binary, a symlink, or new to a \
             --store-docs index); search it with rg"
        )
    };
    let files: [(&str, &[u8]); 6] = [
        ("a.c", b"printk one\n"),
        ("sub/c.c", b"printk three\n"),
        (".hidden.c", b"printk hidden\n"),
        (".ignore", b"ignored/\n"),
        ("ignored/i.c", b"printk ignored\n"),
        ("bin.c", b"printk\0binary\n"),
    ];
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let all = dotted_tree(tmp.path(), "all", &files, store_docs);
        std::os::unix::fs::symlink("a.c", all.join("link.c")).unwrap();
        // A link out of the tree leads to a file the index does not hold.
        std::fs::create_dir(tmp.path().join("elsewhere")).unwrap();
        std::fs::write(tmp.path().join("elsewhere/x.c"), "printk x\n").unwrap();
        let away = tmp.path().join("elsewhere/x.c");
        std::os::unix::fs::symlink(away, all.join("out.c")).unwrap();
        // Directories in which rg reads nothing either.
        std::fs::create_dir(all.join("empty")).unwrap();
        std::fs::create_dir_all(all.join("keep")).unwrap();
        std::fs::write(all.join("keep/.keep"), "").unwrap();
        std::fs::create_dir_all(all.join("bins")).unwrap();
        std::fs::write(all.join("bins/b.dat"), b"printk\0binary\n").unwrap();
        let at = |p: &str| all.join(p).display().to_string();
        let search = |paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|p| at(p)).collect();
            let terms: Vec<&str> = ["printk"]
                .into_iter()
                .chain(paths.iter().map(String::as_str))
                .collect();
            query(&all, &["-l"], &terms)
        };
        // A file or a directory the index holds is searched, as is the tree.
        // A link to one of them is searched as its target.
        for held in ["a.c", "sub", "sub/c.c", ".", "link.c"] {
            assert!(search(&[held]).is_ok(), "{store_docs} {held}");
        }
        // Each kind that the index skips is named, as typed, and the PATHs
        // that hold files are searched all the same.
        for skipped in [".hidden.c", "ignored", "ignored/i.c", "bin.c", "out.c"] {
            let error = search(&[skipped]).err().unwrap();
            assert_eq!(error, said(&at(skipped)), "{store_docs} {skipped}");
        }
        // A directory in which rg finds nothing is no error: the search
        // finds nothing too.
        for nothing in ["empty", "keep", "bins"] {
            assert!(search(&[nothing]).is_ok(), "{store_docs} {nothing}");
        }
        let both = search(&["a.c", ".hidden.c", "empty", "ignored"])
            .err()
            .unwrap();
        assert_eq!(
            both,
            format!("{}\n{}", said(&at(".hidden.c")), said(&at("ignored"))),
            "{store_docs}"
        );
        // A file added since the index is held, as the files layout reads it;
        // a stored-docs index never looks, and says so in the same words.
        std::fs::write(all.join("new.c"), "printk new\n").unwrap();
        std::fs::write(all.join(".new.c"), "printk new\n").unwrap();
        assert_eq!(search(&["new.c"]).is_ok(), !store_docs, "{store_docs}");
        assert!(search(&[".new.c"]).is_err(), "{store_docs}");
        // A file deleted since the index is no PATH at all.
        std::fs::remove_file(all.join("a.c")).unwrap();
        let index = all.join(INDEX_DIR).display().to_string();
        let gone = dispatch(argv(&["--index", &index, "-l", "printk", &at("a.c")]));
        let gone = gone.err().unwrap_or_default();
        assert!(gone.contains("No such file"), "{store_docs} {gone}");
    }
}

#[test]
fn a_single_file_path_prints_no_file_name() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, _) = trees(tmp.path(), store_docs);
        let c = all.join("sub/c.c").display().to_string();
        let one = |flags: &[&str]| printed(&all, flags, &["printk", &c]);
        assert_eq!(one(&[]), "printk three alpha\n");
        assert_eq!(one(&["-n"]), "2:printk three alpha\n");
        assert_eq!(one(&["-c"]), "1\n");
        assert_eq!(one(&["-l"]), format!("{c}\n"));
        let begin = timeless_lines(&one(&["--json", "--matches"]))[0].clone();
        assert_eq!(begin["data"]["path"]["text"], c.as_str());
    }
}

/// A search over `sub/c.c` and `sub`, which reach `sub/c.c` twice. The
/// expected texts are what rg 15.2.0 prints for the same arguments, sorted by
/// path.
#[test]
fn a_file_two_paths_reach_prints_once_for_each() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, _) = trees(tmp.path(), store_docs);
        let sub = all.join("sub").display().to_string();
        let c = format!("{sub}/c.c");
        let d = format!("{sub}/d.h");
        let run =
            |flags: &[&str], terms: &[&str]| printed(&all, flags, &[terms, &[&c, &sub]].concat());
        assert_eq!(
            run(&["-n"], &["printk"]),
            format!("{c}:2:printk three alpha\n{c}:2:printk three alpha\n{d}:1:alpha printk\n")
        );
        assert_eq!(run(&["-l"], &["printk"]), format!("{c}\n{c}\n{d}\n"));
        for flag in ["-c", "--count-matches"] {
            assert_eq!(run(&[flag], &["printk"]), format!("{c}:1\n{c}:1\n{d}:1\n"));
        }
        // The expression engine copies a file too.
        let expr = ["--expr", "printk AND alpha"];
        assert_eq!(
            run(&[&expr[..], &["-n"]].concat(), &[]),
            format!("{c}:2:printk three alpha\n{c}:2:printk three alpha\n{d}:1:alpha printk\n")
        );
        assert_eq!(
            run(&[&expr[..], &["-l"]].concat(), &[]),
            format!("{c}\n{c}\n{d}\n")
        );
        assert_eq!(
            run(&[&expr[..], &["-c"]].concat(), &[]),
            format!("{c}:1\n{c}:1\n{d}:1\n")
        );
        // Each copy opens its own begin event.
        let json = run(&["--json", "--matches"], &["printk"]);
        let begins = timeless_lines(&json)
            .into_iter()
            .filter(|v| v["type"] == "begin")
            .count();
        assert_eq!(begins, 3);
        // A context group closes before the next copy of the file.
        assert_eq!(
            run(&["-n", "-B1"], &["printk"]),
            format!(
                "{c}-1-first\n{c}:2:printk three alpha\n--\n{c}-1-first\n\
                 {c}:2:printk three alpha\n--\n{d}:1:alpha printk\n"
            )
        );
    }
}

/// rg 15.2.0 says "3 files contained matches", "3 files searched" and "63
/// bytes searched" for the same arguments.
#[test]
fn stats_count_each_copy_of_a_file() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, _) = trees(tmp.path(), store_docs);
        let sub = all.join("sub").display().to_string();
        let c = format!("{sub}/c.c");
        for (paths, want) in [
            (
                vec![sub.clone()],
                ["2 files contained", "2 files searched", "38 bytes"],
            ),
            (
                vec![c.clone(), sub.clone()],
                ["3 files contained", "3 files searched", "63 bytes"],
            ),
        ] {
            let out = printed(
                &all,
                &["--stats", "-n"],
                &[
                    &["printk"][..],
                    &paths.iter().map(String::as_str).collect::<Vec<_>>(),
                ]
                .concat(),
            );
            for line in want {
                assert!(out.contains(line), "{paths:?} {line}: {out}");
            }
        }
    }
}

/// The JSON summary counts the index plus each extra copy, so it never says
/// more files matched than were searched. rg says 4 and 4 for `sub sub`.
#[test]
fn the_json_summary_counts_each_copy() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let (all, _) = trees(tmp.path(), store_docs);
        let sub = all.join("sub").display().to_string();
        let json = printed(&all, &["--json", "--matches"], &["printk", &sub, &sub]);
        let summary = timeless_lines(&json)
            .into_iter()
            .find(|v| v["type"] == "summary")
            .unwrap();
        let stats = &summary["data"]["stats"];
        let (searches, matched) = (&stats["searches"], &stats["searches_with_match"]);
        assert_eq!(matched, 4, "{summary}");
        assert_eq!(searches, 7, "{summary}");
    }
}

/// A BOM is not searched, in a copy as in the first. rg 15.2.0 says 8 bytes
/// for `a.txt a.txt` under --json and --stats, 4 in each file's event.
#[test]
fn an_extra_copy_leaves_its_bom_out() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        let bom: &[u8] = b"\xef\xbb\xbffoo\n";
        let all = dotted_tree(tmp.path(), "t", &[("a.txt", bom)], store_docs);
        let a = all.join("a.txt").display().to_string();
        let json = printed(&all, &["--json", "--matches"], &["foo", &a, &a]);
        let summary = timeless_lines(&json)
            .into_iter()
            .find(|v| v["type"] == "summary")
            .unwrap();
        assert_eq!(summary["data"]["stats"]["bytes_searched"], 8, "{summary}");
        let stats = printed(&all, &["--stats"], &["foo", &a, &a]);
        assert!(stats.contains("\n8 bytes searched\n"), "{stats}");
    }
}

#[test]
fn every_way_to_reach_a_file_twice_prints_it_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), true);
    let root = all.display().to_string();
    let sub = format!("{root}/sub");
    let on = |paths: &[&str]| printed(&all, &["-c"], &[&["printk"][..], paths].concat());
    let (a, c, d) = (
        format!("{root}/a.c"),
        format!("{sub}/c.c"),
        format!("{sub}/d.h"),
    );
    let (b, z) = (format!("{root}/b.h"), format!("{root}/z.c"));
    // A directory twice, spelled alike or not: its files stay together.
    let doubled = format!("{c}:1\n{c}:1\n{d}:1\n{d}:1\n");
    assert_eq!(on(&[&sub, &sub]), doubled);
    assert_eq!(on(&[&format!("{sub}/"), &sub]), doubled);
    // The file first or last.
    let both = format!("{c}:1\n{c}:1\n{d}:1\n");
    assert_eq!(on(&[&c, &sub]), both);
    assert_eq!(on(&[&sub, &c]), both);
    // A directory with one inside it.
    assert_eq!(
        on(&[&root, &sub]),
        format!("{a}:1\n{b}:1\n{c}:1\n{c}:1\n{d}:1\n{d}:1\n{z}:1\n")
    );
    // A file given twice.
    assert_eq!(on(&[&c, &c]), format!("{c}:1\n{c}:1\n"));
    // A file that no other PATH reaches is not repeated.
    assert_eq!(on(&[&a, &sub]), format!("{a}:1\n{c}:1\n{d}:1\n"));
}

#[test]
fn a_path_outside_the_tree_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (all, kept) = trees(tmp.path(), false);
    let err = query(&all, &[], &["printk", &kept.display().to_string()])
        .err()
        .unwrap();
    assert_eq!(
        err,
        format!(
            "error: {} is outside the indexed tree at {}",
            kept.display(),
            all.display()
        )
    );
}

#[test]
fn filtered_answers_match_on_a_multi_shard_index() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::SHARD_BYTES.set(Some(16));
        let all = dotted_tree(tmp.path(), "all", &FILES, store_docs);
        let kept = dotted_tree(tmp.path(), "kept", &FILES[2..4], store_docs);
        crate::tests::SHARD_BYTES.set(None);
        let one = dotted_tree(tmp.path(), "one", &FILES, store_docs);
        assert!(read_manifest(&all.join(INDEX_DIR)).unwrap().blobs.len() > 2);
        let sub = |tree: &Path| tree.join("sub").display().to_string();
        for flags in MODES {
            for (more, terms) in [
                (&[][..], &["printk"][..]),
                (&[], &["al[a-z]ha"]),
                (&["--or"], &["printk", "alpha"]),
            ] {
                let flags = &[flags, more].concat()[..];
                same(&all, &kept, &["-g", "sub/**"], flags, terms);
                same(&all, &kept, &["-g", "/sub/*"], flags, terms);
                let pathed = |tree: &Path| {
                    let sub = sub(tree);
                    let terms = [terms, &[sub.as_str()]].concat();
                    printed(tree, flags, &terms).replace(&sub, "SUB")
                };
                assert_eq!(
                    comparable(flags, &pathed(&all)),
                    comparable(flags, &pathed(&one)),
                    "{flags:?} {terms:?}"
                );
            }
            let expr = [&["--expr", "printk AND alpha"], flags].concat();
            same(&all, &kept, &["-g", "sub/**"], &expr, &[]);
        }
    }
}

#[test]
fn reading_instead_of_locating_answers_alike() {
    for store_docs in LAYOUTS {
        let tmp = tempfile::tempdir().unwrap();
        crate::tests::SHARD_BYTES.set(Some(16));
        let all = dotted_tree(tmp.path(), "all", &FILES, store_docs);
        let kept = dotted_tree(tmp.path(), "kept", &FILES[2..4], store_docs);
        crate::tests::SHARD_BYTES.set(None);
        for band in [(0.0, 0.0), (f64::INFINITY, f64::INFINITY)] {
            crate::tests::BAND.set(Some(band));
            for flags in MODES {
                same(&all, &kept, &["-g", "sub/**"], flags, &["printk"]);
                let either = [flags, &["--or"]].concat();
                same(
                    &all,
                    &kept,
                    &["-g", "sub/**"],
                    &either,
                    &["printk", "al[a-z]ha"],
                );
            }
            crate::tests::BAND.set(None);
        }
    }
}

#[test]
fn a_filtered_folded_literal_reports_its_walk() {
    // Each -i term is walked to count it, then read or located from its
    // walk: its latency holds the walk either way.
    const WALK_US: u64 = 60_000_000;
    let tmp = tempfile::tempdir().unwrap();
    let (all, _) = trees(tmp.path(), false);
    crate::tests::WALK_US.set(Some(WALK_US));
    let latencies = |band| {
        crate::tests::BAND.set(Some(band));
        let r = query(&all, &["-g", "sub/**", "-i"], &["PRINTK", "ALPHA"]);
        crate::tests::BAND.set(None);
        let r = r.unwrap().queries;
        r.iter().map(|q| q.latency_us).collect::<Vec<_>>()
    };
    let located = latencies((f64::INFINITY, f64::INFINITY));
    let read = latencies((0.0, 0.0));
    crate::tests::WALK_US.set(None);
    for (how, us) in [("located", located), ("read", read)] {
        assert!(us.iter().all(|&us| us >= WALK_US), "{how} {us:?}");
    }
}

#[test]
fn a_filtered_literal_reads_or_locates_by_cost() {
    let tmp = tempfile::tempdir().unwrap();
    let common = "printk ".repeat(40) + "alpha\n";
    let files: [(&str, &[u8]); 3] = [
        ("a.c", b"printk alpha\n"),
        ("sub/c.c", common.as_bytes()),
        ("sub/z.h", b"nothing\n"),
    ];
    crate::tests::SHARD_BYTES.set(Some(16));
    let all = dotted_tree(tmp.path(), "all", &files, true);
    crate::tests::SHARD_BYTES.set(None);
    // sub/z.h, the last document, cut off the shard: reading it fails.
    let index = all.join(INDEX_DIR);
    let manifest = read_manifest(&index).unwrap();
    let offsets = crate::manifest::shard_offsets(&manifest.doc_lens).unwrap();
    let shard = std::fs::OpenOptions::new()
        .write(true)
        .open(index.join(DOCS_SHARD))
        .unwrap();
    shard.set_len(offsets[manifest.files.len() - 1]).unwrap();
    let sub = ["-g", "sub/**", "-l"];
    assert!(query(&all, &sub, &["printk"]).is_err());
    assert_eq!(printed(&all, &sub, &["alpha"]), "sub/c.c\n");
    assert_eq!(
        printed(&all, &["-g", "*.[ch]", "-l"], &["printk"]),
        "a.c\nsub/c.c\n"
    );
}

#[test]
fn a_filtered_folded_literal_reads_or_locates_by_cost() {
    let tmp = tempfile::tempdir().unwrap();
    let common = "Printk ".repeat(40) + "alpha\n";
    let files: [(&str, &[u8]); 3] = [
        ("a.c", b"printk alpha\n"),
        ("sub/c.c", common.as_bytes()),
        ("sub/z.h", b"nothing\n"),
    ];
    // One shard: its 41 rows of `printk` cost more to locate than reading
    // the 2 kept files.
    let all = dotted_tree(tmp.path(), "all", &files, true);
    cut_the_last_document(&all);
    let sub = ["-g", "sub/**", "-l", "-i"];
    assert!(query(&all, &sub, &["PRINTK"]).is_err());
    assert_eq!(printed(&all, &sub, &["ALPHA"]), "sub/c.c\n");
}

/// The last document cut off the documents shard: reading it fails.
fn cut_the_last_document(tree: &Path) {
    let index = tree.join(INDEX_DIR);
    let manifest = read_manifest(&index).unwrap();
    let offsets = crate::manifest::shard_offsets(&manifest.doc_lens).unwrap();
    let shard = std::fs::OpenOptions::new()
        .write(true)
        .open(index.join(DOCS_SHARD))
        .unwrap();
    shard.set_len(offsets[manifest.files.len() - 1]).unwrap();
}

#[test]
fn a_filtered_folded_literal_common_only_elsewhere_is_located() {
    // `printk` fills a.c, outside the filter, and is in none of the 5 kept
    // files. Its 40 rows cost 28 µs to locate, less than reading the kept
    // files at 10 µs each, so it is located, and sub/z.h is not read. Its
    // density over the shard would guess that locating also reads most of
    // the kept files.
    let tmp = tempfile::tempdir().unwrap();
    let dense = "Printk ".repeat(40) + "\n";
    let files: [(&str, &[u8]); 6] = [
        ("a.c", dense.as_bytes()),
        ("sub/1.c", b"nothing here\n"),
        ("sub/2.c", b"nothing here\n"),
        ("sub/3.c", b"nothing here\n"),
        ("sub/4.c", b"nothing here\n"),
        ("sub/z.h", b"nothing\n"),
    ];
    let all = dotted_tree(tmp.path(), "all", &files, true);
    cut_the_last_document(&all);
    let sub = ["-g", "sub/**", "-l", "-i"];
    crate::tests::BAND.set(Some((10.0, 10.0)));
    let located = query(&all, &sub, &["PRINTK"]);
    // Free reads: the rows cost more, and the kept files are read.
    crate::tests::BAND.set(Some((0.0, 0.0)));
    let read = query(&all, &sub, &["PRINTK"]);
    crate::tests::BAND.set(None);
    assert!(located.is_ok(), "{:?}", located.err());
    assert!(read.is_err());
}
