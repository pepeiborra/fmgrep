use super::*;

const DOCS: [&[u8]; 18] = [
    b"",
    b"\n",
    b"\n\n",
    b"x\n\n",
    b"alpha one\nbeta\n",
    b"alpha last",
    b"one\r\ntwo\r\n",
    b"  \t\n",
    b"xxx\nyyy",
    b"a\nb\nc",
    b"word\nword2 x",
    b"caf\xc3\xa9 KELVIN \xe2\x84\xaa\n",
    b"\xff\xfe raw bytes\n",
    b"only\n",
    b"ALPHA\nalpha\n",
    b"end with space \n",
    b"tab\there\n",
    b"x\n\xa9\r",
];

const PATTERNS: [&str; 24] = [
    r"\s",
    r"[^x]",
    r"\Aalpha",
    r"one\z",
    r"^$",
    r"$",
    r"(?s).",
    r"a*",
    r"(?-m)^b",
    r"\W",
    r"\bword\b",
    r"x$",
    r"^y",
    r"\s+\z",
    r"[^a-z]+",
    r"(?-m)$",
    r"\Ay",
    r"(a|[\n\r])",
    r"[\s\S]",
    r"\x20$",
    r"k",
    r"\r$",
    r"(\Ab|c\z)",
    r"^\s*$",
];

fn re(src: &str, mode: MatchMode) -> RegexMatcher {
    matching::matcher("", Some(src), mode).unwrap().unwrap()
}

fn scan(src: &str, mode: MatchMode, doc: &[u8]) -> bool {
    let search = DocSearch::new(
        re(src, mode),
        QueryOutput::summary(crate::matching::Brief::Files),
        mode,
    );
    search.doc("", doc).unwrap().is_some()
}

fn set_of<'a>(srcs: &[&'a str], matchers: &'a [RegexMatcher], mode: MatchMode) -> LeafSet<'a> {
    let leaves: Vec<Leaf<'a>> = srcs
        .iter()
        .zip(matchers)
        .map(|(src, matcher)| Leaf::Pattern { src, matcher })
        .collect();
    LeafSet::new(&leaves, mode)
}

fn filled(set: &LeafSet<'_>, doc: &[u8]) -> Vec<bool> {
    let mut known = vec![None; set.tests.len()];
    set.fill(doc, &mut known);
    known.into_iter().map(Option::unwrap).collect()
}

#[test]
fn set_membership_equals_line_scan() {
    for ignore_case in [false, true] {
        let mode = MatchMode {
            ignore_case,
            ..MatchMode::default()
        };
        let matchers: Vec<RegexMatcher> = PATTERNS.iter().map(|p| re(p, mode)).collect();
        let set = set_of(&PATTERNS, &matchers, mode);
        assert!(set.set.is_some());
        for doc in DOCS {
            let got = filled(&set, doc);
            for (p, got) in PATTERNS.iter().zip(got) {
                assert_eq!(
                    got,
                    scan(p, mode, doc),
                    "-i={ignore_case} {p:?} on {:?}",
                    String::from_utf8_lossy(doc)
                );
            }
        }
    }
    // Under -U a pattern that cannot match a terminator keeps the line path.
    let mode = MatchMode {
        multiline: true,
        ..MatchMode::default()
    };
    let srcs = [r"\bword\b", r"alpha \w+", r"[a-z]{3}"];
    let matchers: Vec<RegexMatcher> = srcs.iter().map(|p| re(p, mode)).collect();
    let set = set_of(&srcs, &matchers, mode);
    assert!(set.tests.iter().all(|t| matches!(t, Test::Set(..))));
    for doc in DOCS {
        for (p, got) in srcs.iter().zip(filled(&set, doc)) {
            assert_eq!(got, scan(p, mode, doc), "-U {p:?}");
        }
    }
}

#[test]
fn line_rule_leaves_share_the_set_and_word_leaves_search_alone() {
    let srcs = [r"alpha", r"\w+", r"one", r"", r"alpha one"];
    for (word, line) in [(false, true), (true, false)] {
        let mode = MatchMode {
            word,
            line,
            ..MatchMode::default()
        };
        let matchers: Vec<RegexMatcher> = srcs.iter().map(|p| re(p, mode)).collect();
        let set = set_of(&srcs, &matchers, mode);
        for t in &set.tests {
            // A whole-line rule is a line anchor on each side; the half
            // word boundaries are decoded across the line start, so a
            // word leaf is searched on its own.
            assert_eq!(matches!(t, Test::Set(..)), line);
        }
        for doc in DOCS {
            for (p, got) in srcs.iter().zip(filled(&set, doc)) {
                assert_eq!(
                    got,
                    scan(p, mode, doc),
                    "-w={word} -x={line} {p:?} on {:?}",
                    String::from_utf8_lossy(doc)
                );
            }
        }
    }
    // The set tests the wrapped pattern: a line that merely holds the leaf
    // is no member.
    let mode = MatchMode {
        line: true,
        ..MatchMode::default()
    };
    let matchers = [re("foo", mode)];
    let set = set_of(&["foo"], &matchers, mode);
    assert_eq!(filled(&set, b"foo bar\n"), [false]);
    assert_eq!(filled(&set, b"foo bar\nfoo\n"), [true]);
}

#[test]
fn crlf_and_multiline_leaves_use_their_own_scan() {
    let cases: [(&str, MatchMode); 5] = [
        (r"(?R)two$", MatchMode::default()),
        (r"\B\r", MatchMode::default()),
        (
            r"a\nb",
            MatchMode {
                multiline: true,
                ..MatchMode::default()
            },
        ),
        (
            r"\Aa",
            MatchMode {
                multiline: true,
                ..MatchMode::default()
            },
        ),
        (
            r"(?s)b.*\z",
            MatchMode {
                multiline: true,
                dotall: true,
                ..MatchMode::default()
            },
        ),
    ];
    for (src, mode) in cases {
        let matchers = [re(src, mode)];
        let set = set_of(&[src], &matchers, mode);
        assert!(matches!(set.tests[0], Test::Own(_)), "{src}");
        for doc in DOCS {
            assert_eq!(
                filled(&set, doc),
                [scan(src, mode, doc)],
                "{src:?} on {doc:?}"
            );
        }
    }
}

#[test]
fn literal_leaves_match_by_containment() {
    let set = LeafSet::new(
        &[
            Leaf::Literal(b"a\nb"),
            Leaf::Literal(b""),
            Leaf::Never,
            Leaf::Literal(b"beta"),
        ],
        MatchMode::default(),
    );
    assert_eq!(filled(&set, b"a\nb\nc"), [true, false, false, false]);
    assert_eq!(
        filled(&set, b"alpha one\nbeta\n"),
        [false, false, false, true]
    );
    // A known answer is kept, never recomputed.
    let mut known = [Some(false), None, None, Some(false)];
    set.fill(b"a\nb beta", &mut known);
    assert_eq!(known, [Some(false), Some(false), Some(false), Some(false)]);
}
