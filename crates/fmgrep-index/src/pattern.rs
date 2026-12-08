use crate::{RegexError, UNIFIED_SEPARATOR};

use crate::automaton::{DeferredPlan, MAX_ANCHOR, RegexPlan, regex_plan};
use crate::fold::{FoldPlan, fold_plan};
use crate::matching::MatchMode;

/// Overlapping occurrences of `finder`'s needle; an empty needle counts 0.
pub fn count_overlapping(haystack: &[u8], finder: &memchr::memmem::Finder<'_>) -> u64 {
    if finder.needle().is_empty() {
        return 0;
    }
    let mut count = 0u64;
    let mut start = 0usize;
    while let Some(rel) = finder.find(&haystack[start..]) {
        count += 1;
        start += rel + 1;
    }
    count
}

/// The lines of `raw`: a last line needs no terminator.
fn line_count(raw: &[u8]) -> u64 {
    let ends = memchr::memchr_iter(b'\n', raw).count() as u64;
    ends + u64::from(raw.last().is_some_and(|&b| b != b'\n'))
}

/// Inputs longer than this never seed the quadratic
/// [`longest_common_substring`].
const ANCHOR_LEN_CAP: usize = 1024;

/// Longest common byte substring of `a` and `b` (quadratic DP over the shorter
/// outer loop). Over-long inputs degrade to empty (no anchor) rather than
/// paying quadratic cost on adversarial patterns.
fn longest_common_substring(a: &[u8], b: &[u8]) -> Vec<u8> {
    if a.len() > ANCHOR_LEN_CAP || b.len() > ANCHOR_LEN_CAP {
        return Vec::new();
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut prev = vec![0usize; long.len() + 1];
    let (mut best_len, mut best_end) = (0usize, 0usize);
    for (i, &sb) in short.iter().enumerate() {
        let mut cur = vec![0usize; long.len() + 1];
        for (j, &lb) in long.iter().enumerate() {
            if sb == lb {
                cur[j + 1] = prev[j] + 1;
                if cur[j + 1] > best_len {
                    best_len = cur[j + 1];
                    best_end = i + 1;
                }
            }
        }
        prev = cur;
    }
    short[best_end - best_len..best_end].to_vec()
}

/// Longest byte string every match of `hir` must contain, or `None` when no
/// non-empty such string is known. Sound: FM absence of it proves no match.
pub fn required_literal(hir: &regex_syntax::hir::Hir) -> Option<Vec<u8>> {
    use regex_syntax::hir::HirKind;
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(_) => None,
        HirKind::Literal(lit) => {
            if lit.0.is_empty() {
                None
            } else {
                Some(lit.0.to_vec())
            }
        }
        HirKind::Capture(cap) => required_literal(&cap.sub),
        HirKind::Repetition(rep) => {
            if rep.min == 0 {
                None
            } else {
                required_literal(&rep.sub)
            }
        }
        HirKind::Concat(hirs) => hirs
            .iter()
            .filter_map(required_literal)
            .max_by_key(Vec::len),
        HirKind::Alternation(hirs) => {
            let mut acc: Option<Vec<u8>> = None;
            for h in hirs {
                let lit = required_literal(h)?;
                acc = Some(match acc {
                    None => lit,
                    Some(a) => longest_common_substring(&a, &lit),
                });
                if acc.as_ref().is_some_and(Vec::is_empty) {
                    return None;
                }
            }
            acc.filter(|s| !s.is_empty())
        }
    }
}

/// Literals every match of `hir` must contain: a concat's children's, else
/// [`required_literal`].
fn required_literals(hir: &regex_syntax::hir::Hir) -> Vec<Vec<u8>> {
    use regex_syntax::hir::HirKind;
    match hir.kind() {
        HirKind::Concat(hirs) => hirs.iter().flat_map(required_literals).collect(),
        HirKind::Capture(cap) => required_literals(&cap.sub),
        HirKind::Repetition(rep) if rep.min > 0 => required_literals(&rep.sub),
        _ => required_literal(hir).into_iter().collect(),
    }
}

/// `hir`'s separator-free required literals not contained in `anchor` or in a
/// longer one kept, longest first.
fn others_of(hir: &regex_syntax::hir::Hir, anchor: &[u8]) -> Vec<Vec<u8>> {
    let mut lits = required_literals(hir);
    lits.retain(|lit| !lit.is_empty() && !lit.contains(&UNIFIED_SEPARATOR));
    lits.sort_by_key(|lit| std::cmp::Reverse(lit.len()));
    let mut kept: Vec<Vec<u8>> = Vec::new();
    for lit in lits {
        let within = |k: &[u8]| memchr::memmem::find(k, &lit).is_some();
        if !within(anchor) && !kept.iter().any(|k| within(k)) {
            kept.push(lit);
        }
    }
    kept
}

/// The bytes `pattern` matches when it is nothing but a literal, `HscEnv`,
/// `StgClosure \*` or `a\.b`: what `regex::escape` writes for them. Such a
/// pattern is answered as the literal is, from the index alone. A pattern
/// with any other part, a flag, a class, a repetition or an assertion, is
/// not plain, nor is one that holds a newline, a NUL (which rg refuses) or is
/// not UTF-8: the regex
/// path gives each its own error or answer. An inline flag such as `(?-i)`
/// is no part of the bytes yet changes how they match under -i or -S, so a
/// pattern with a `(?` is left to the regex path too; no escaped literal
/// holds that text.
pub fn plain_literal(pattern: &str) -> Option<String> {
    use regex_syntax::hir::HirKind;
    if pattern.contains("(?") {
        return None;
    }
    // Only literal characters: a class is no literal, even of one
    // character. `[a--A]` is `a` as written, and empty under -i, where
    // the literal `a` would match `a` and `A`.
    use regex_syntax::ast::Ast;
    let ast = regex_syntax::ast::parse::Parser::new()
        .parse(pattern)
        .ok()?;
    let literal = |a: &Ast| matches!(a, Ast::Literal(_));
    if !(literal(&ast) || matches!(&ast, Ast::Concat(c) if c.asts.iter().all(literal))) {
        return None;
    }
    let hir = regex_syntax::ParserBuilder::new()
        .multi_line(true)
        .build()
        .parse(pattern)
        .ok()?;
    let HirKind::Literal(lit) = hir.kind() else {
        return None;
    };
    let text = std::str::from_utf8(&lit.0).ok()?;
    (!text.is_empty() && !text.contains(['\n', '\0'])).then(|| text.to_owned())
}

/// Whether rg's smart case reads `patterns` case-insensitively: some literal
/// holds a letter in them, and no uppercase one does. A class such as `\S`,
/// `\p{Lu}` or `\W` is no literal; the pattern `\.` is. A pattern that does
/// not parse says nothing here: the search reports it.
pub fn smart_case_folds<'a>(patterns: impl IntoIterator<Item = &'a str>) -> bool {
    use regex_syntax::ast::{Ast, ClassSet, ClassSetItem, Literal};
    #[derive(Default)]
    struct Seen {
        any_literal: bool,
        any_uppercase: bool,
    }
    impl Seen {
        fn literal(&mut self, lit: &Literal) {
            self.any_literal = true;
            self.any_uppercase |= lit.c.is_uppercase();
        }
        fn set(&mut self, set: &ClassSet) {
            match set {
                ClassSet::Item(item) => self.item(item),
                ClassSet::BinaryOp(op) => {
                    self.set(&op.lhs);
                    self.set(&op.rhs);
                }
            }
        }
        fn item(&mut self, item: &ClassSetItem) {
            match item {
                ClassSetItem::Literal(lit) => self.literal(lit),
                ClassSetItem::Range(range) => {
                    self.literal(&range.start);
                    self.literal(&range.end);
                }
                ClassSetItem::Bracketed(class) => self.set(&class.kind),
                ClassSetItem::Union(union) => union.items.iter().for_each(|i| self.item(i)),
                _ => {}
            }
        }
        fn ast(&mut self, ast: &Ast) {
            match ast {
                Ast::Literal(lit) => self.literal(lit),
                Ast::ClassBracketed(class) => self.set(&class.kind),
                Ast::Repetition(rep) => self.ast(&rep.ast),
                Ast::Group(group) => self.ast(&group.ast),
                Ast::Alternation(alt) => alt.asts.iter().for_each(|a| self.ast(a)),
                Ast::Concat(concat) => concat.asts.iter().for_each(|a| self.ast(a)),
                _ => {}
            }
        }
    }
    let mut seen = Seen::default();
    for pattern in patterns {
        if let Ok(ast) = regex_syntax::ast::parse::Parser::new().parse(pattern) {
            seen.ast(&ast);
        }
    }
    seen.any_literal && !seen.any_uppercase
}

/// One regex compiled once, plus the literals the FM-index prunes it with.
pub struct PreparedPattern {
    re: regex::bytes::Regex,
    anchor: Option<Vec<u8>>,
    others: Vec<Vec<u8>>,
    literal: Option<Vec<u8>>,
    fold: Option<FoldPlan>,
    automaton: Option<RegexPlan>,
    deferred: Option<DeferredPlan>,
    /// The empty pattern, which matches every line.
    empty: bool,
}

/// The regex that counts matches of `pattern` as `-w` or `-x` narrows them.
/// It is built from the parsed pattern, as grep-regex wraps it: wrapping the
/// text would let an unbalanced pattern compile, and a `#` comment under
/// `(?x)` swallow the closing parenthesis.
fn wrapped_regex(pattern: &str, mode: MatchMode) -> Result<regex::bytes::Regex, RegexError> {
    let text = match regex_syntax::ParserBuilder::new()
        .utf8(false)
        .case_insensitive(mode.ignore_case)
        .build()
        .parse(pattern)
    {
        Ok(hir) => crate::matching::wrap(hir, mode).to_string(),
        Err(_) if mode.line => format!("(?m:^)(?:{pattern})(?m:$)"),
        Err(_) => format!("\\b{{start-half}}(?:{pattern})\\b{{end-half}}"),
    };
    regex::bytes::RegexBuilder::new(&text)
        .case_insensitive(mode.ignore_case)
        .build()
        .map_err(|e| RegexError::new(pattern, e.to_string()))
}

/// The anchor of a parsed pattern: its required literal, unless that literal
/// holds the separator byte.
fn anchor_of(hir: &regex_syntax::hir::Hir) -> Option<Vec<u8>> {
    required_literal(hir).filter(|lit| !lit.is_empty() && !lit.contains(&UNIFIED_SEPARATOR))
}

/// `hir` as a literal whose occurrences cannot overlap, span a line or a
/// separator, or touch a BOM byte.
fn counted_literal(hir: &regex_syntax::hir::Hir) -> Option<Vec<u8>> {
    let regex_syntax::hir::HirKind::Literal(lit) = hir.kind() else {
        return None;
    };
    let bytes = &lit.0;
    (bytes.is_ascii()
        && !bytes.contains(&UNIFIED_SEPARATOR)
        && crate::matching::literal_counts_are_exact(bytes))
    .then(|| bytes.to_vec())
}

impl PreparedPattern {
    /// Compile `pattern` under rg's default mode.
    #[cfg(any(test, feature = "test-support"))]
    pub fn prepare(pattern: &str) -> Result<Self, RegexError> {
        Self::prepare_with(pattern, MatchMode::default())
    }

    /// Compile `pattern` under `mode`; an invalid pattern is a
    /// [`RegexError`] naming it. The empty pattern matches every line, as in
    /// rg, and narrows nothing. Every prune comes from one HIR parsed with
    /// the matcher's flags; [`Self::count`]'s regex carries only `-i`.
    pub fn prepare_with(pattern: &str, mode: MatchMode) -> Result<Self, RegexError> {
        let re = regex::bytes::RegexBuilder::new(pattern)
            .case_insensitive(mode.ignore_case)
            .build()
            .map_err(|e| RegexError::new(pattern, e.to_string()))?;
        let re = match mode.wrapped() {
            true => wrapped_regex(pattern, mode)?,
            false => re,
        };
        // A pattern the HIR parser refuses (it rejects matching invalid
        // UTF-8, which `regex::bytes` allows) simply prunes with nothing.
        let hir = regex_syntax::ParserBuilder::new()
            .multi_line(true)
            .dot_matches_new_line(mode.multiline && mode.dotall)
            .case_insensitive(mode.ignore_case)
            .build()
            .parse(pattern)
            .ok();
        let anchor = hir.as_ref().and_then(anchor_of);
        let literal = hir.as_ref().and_then(counted_literal);
        let fold = hir
            .as_ref()
            .filter(|_| mode.ignore_case)
            .and_then(fold_plan);
        let short = anchor.as_ref().map_or(0, Vec::len) <= MAX_ANCHOR;
        let automaton = hir
            .as_ref()
            .filter(|_| fold.is_none() && short)
            .and_then(|hir| regex_plan(pattern, hir, mode));
        let deferred = hir
            .as_ref()
            .zip(anchor.as_deref())
            .filter(|_| fold.is_none() && !short)
            .and_then(|(hir, anchor)| DeferredPlan::new(hir, anchor));
        let others = hir
            .as_ref()
            .zip(anchor.as_deref())
            .filter(|_| fold.is_none() && automaton.is_none())
            .map_or_else(Vec::new, |(hir, anchor)| others_of(hir, anchor));
        Ok(Self {
            re,
            anchor,
            others,
            literal: literal.filter(|_| !mode.wrapped()),
            fold,
            automaton,
            deferred,
            empty: pattern.is_empty() && !mode.wrapped(),
        })
    }

    /// The branching fold plan, or `None` when this pattern has no usable one.
    pub fn fold(&self) -> Option<&FoldPlan> {
        self.fold.as_ref()
    }

    /// The plan every shard walks: built at prepare time for an anchor of at
    /// most [`MAX_ANCHOR`] bytes.
    pub fn automaton(&self) -> Option<&RegexPlan> {
        self.automaton.as_ref()
    }

    /// Exact non-overlapping count over `raw`: `find_iter` is the pinned
    /// `Matches` semantics (`/aa/` on `"aaaa"` is 2).
    pub fn count(&self, raw: &[u8]) -> u64 {
        if self.empty {
            // Every line holds one match; the bytes between positions do not.
            return line_count(raw);
        }
        self.re.find_iter(raw).count() as u64
    }

    pub fn is_match(&self, raw: &[u8]) -> bool {
        self.re.is_match(raw)
    }
}

/// The literal `p` is, when its FM count per document equals
/// [`PreparedPattern::count`] on the BOM-stripped document.
pub fn literal(p: &PreparedPattern) -> Option<&[u8]> {
    p.literal.as_deref()
}

/// Whether `p` is a literal under `-i`, walked through its case variants.
pub fn fold_planned(p: &PreparedPattern) -> bool {
    p.fold.is_some()
}

/// Whether the FM-index can narrow `p` at all; with `false` every document
/// is a candidate.
pub fn narrows(p: &PreparedPattern) -> bool {
    p.anchor.is_some() || p.fold.is_some() || p.automaton.is_some()
}

/// The literal every match of `p` holds, never holding the separator.
pub fn anchor(p: &PreparedPattern) -> Option<&[u8]> {
    p.anchor.as_deref()
}

/// Required literals of `p` besides its anchor, for the literal route only.
pub fn others(p: &PreparedPattern) -> &[Vec<u8>] {
    &p.others
}

/// The plan a shard walks where `p`'s longer anchor occurs.
pub fn deferred(p: &PreparedPattern) -> Option<&DeferredPlan> {
    p.deferred.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rg's `-i` mode, the one every fold plan is built under.
    fn ci() -> MatchMode {
        MatchMode {
            ignore_case: true,
            ..MatchMode::default()
        }
    }

    fn anchor_bytes(pattern: &str) -> Option<Vec<u8>> {
        regex_syntax::Parser::new()
            .parse(pattern)
            .ok()
            .and_then(|hir| required_literal(&hir))
    }

    #[test]
    fn required_literal_extraction() {
        // Pure literals anchor on themselves.
        assert_eq!(anchor_bytes("printk"), Some(b"printk".to_vec()));
        // Concatenation: longest child wins (ties go to the last max).
        assert_eq!(anchor_bytes("pre.*post"), Some(b"post".to_vec()));
        assert_eq!(anchor_bytes("\\d+_lock"), Some(b"_lock".to_vec()));
        assert_eq!(anchor_bytes("[ab]+c"), Some(b"c".to_vec()));
        // Captures and min>0 repetitions propagate (the anchor is the repeated
        // unit, not its expansion).
        assert_eq!(anchor_bytes("(kmalloc)"), Some(b"kmalloc".to_vec()));
        assert_eq!(anchor_bytes("a{2,3}b"), Some(b"b".to_vec()));
        // Alternation: longest common substring of branch literals.
        assert_eq!(anchor_bytes("printk|printf"), Some(b"print".to_vec()));
        // No byte common to all branches: no anchor (correct, just unpruned).
        assert_eq!(anchor_bytes("foo|bar"), None);
        assert_eq!(anchor_bytes("a|"), None);
        // Nullable / zero-width classes: no anchor.
        assert_eq!(anchor_bytes("a*"), None);
        assert_eq!(anchor_bytes("x?"), None);
        assert_eq!(anchor_bytes("[ab]+"), None);
        assert_eq!(anchor_bytes("a+|b+"), None);
    }

    #[test]
    fn other_literals_of_a_concat() {
        let lits = |p: &str, mode| {
            let prepared = PreparedPattern::prepare_with(p, mode).unwrap();
            let others: Vec<String> = others(&prepared)
                .iter()
                .map(|o| String::from_utf8_lossy(o).into())
                .collect();
            let anchor = anchor(&prepared).map(|a| String::from_utf8_lossy(a).into_owned());
            (anchor, others)
        };
        let plain = MatchMode::default();
        let want = |a: &str, o: &[&str]| {
            let o: Vec<String> = o.iter().map(ToString::to_string).collect();
            (Some(a.to_string()), o)
        };
        assert_eq!(lits("stg_\\w+_info", plain), want("_info", &["stg_"]));
        assert_eq!(lits("(foo){2}.*barbaz", plain), want("barbaz", &["foo"]));
        // An alternation gives its common substring only.
        assert_eq!(
            lits("(printk|printf)\\(.*KERN_", plain),
            want("KERN_", &["print", "("])
        );
        // Nullable parts, separator-holding and anchor-contained literals give none.
        assert_eq!(lits("(xy)?z*[ab]a\\x00b.*abcd", plain), want("abcd", &[]));
        assert_eq!(lits("abcd\\w+bc", plain), want("abcd", &[]));
        assert_eq!(lits("printk", plain), want("printk", &[]));
        // Under -i only the fold-invariant bytes.
        assert_eq!(lits("abc_1234\\w+x-y", plain), want("abc_1234", &["x-y"]));
        assert_eq!(lits("abc_1234\\w+x-y", ci()), want("_1234", &["-"]));
        // A fold plan or an eager automaton plan gets none.
        let folded = PreparedPattern::prepare_with("x____y-z", ci()).unwrap();
        assert!(folded.fold().is_some() && others(&folded).is_empty());
        let walked = PreparedPattern::prepare("Int(32|64)#").unwrap();
        assert!(walked.automaton().is_some() && others(&walked).is_empty());
    }

    #[test]
    fn plain_literal_is_a_pattern_of_one_literal() {
        for (pattern, literal) in [
            ("HscEnv", "HscEnv"),
            ("StgClosure \\*", "StgClosure *"),
            ("a\\.b", "a.b"),
            ("caf\u{e9}", "caf\u{e9}"),
            ("a b", "a b"),
            ("/a\\.b/", "/a.b/"),
        ] {
            assert_eq!(
                plain_literal(pattern).as_deref(),
                Some(literal),
                "{pattern:?}"
            );
        }
    }

    #[test]
    fn plain_literal_leaves_every_other_pattern_to_the_regex_path() {
        for pattern in [
            "",
            "a.b",
            "a|b",
            "a+",
            "a*",
            "a?",
            "a{2}",
            "[ab]",
            "(a)",
            "^a",
            "a$",
            "\\bword",
            "\\w",
            "\\d+",
            "(?i)abc",
            "(?-i)FOO",
            "\0",
            "a\0b",
            "\\((?-i)f",
            "(?:abc)",
            "a\\nb",
            "a\nb",
            "(",
            "[",
            "a\\",
            "(?-u)\\xff",
        ] {
            assert_eq!(plain_literal(pattern), None, "{pattern:?}");
        }
    }

    #[test]
    fn plain_literal_reads_back_what_escape_writes() {
        // Every string without a newline, from a deterministic walk over the
        // bytes a source file holds.
        let alphabet: Vec<char> = "ab .*+?()[]{}|^$\\#&-~/_\t\u{e9}\u{4e2d}AZ09'\""
            .chars()
            .collect();
        let mut rng = crate::tests::support::Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..4000 {
            let len = 1 + rng.below(8);
            let s: String = (0..len)
                .map(|_| alphabet[rng.below(alphabet.len())])
                .collect();
            assert_eq!(
                plain_literal(&regex::escape(&s)).as_deref(),
                Some(s.as_str()),
                "{s:?}"
            );
        }
    }

    #[test]
    fn plain_literal_leaves_a_class_to_the_regex_path() {
        // A class is no literal, even when it holds one character: `[a--A]`
        // is `a` read as written, and empty under -i.
        for pattern in [
            "[a--A]",
            "[aA--A]",
            "[k--\\x{212A}]",
            "[a--\\p{Lu}]",
            "[^\\x00-\\x60\\x62-\\x{10FFFF}]",
            "[a&&a]",
            "[a]",
        ] {
            assert_eq!(plain_literal(pattern), None, "{pattern:?}");
        }
    }

    #[test]
    fn longest_common_substring_caps_long_inputs() {
        assert_eq!(longest_common_substring(b"printk", b"printf"), b"print");
        assert_eq!(longest_common_substring(b"foo", b"bar"), b"");
        let long = vec![b'a'; ANCHOR_LEN_CAP + 1];
        assert!(longest_common_substring(&long, &long).is_empty());
    }

    #[test]
    fn prepare_rejects_invalid_loudly_and_takes_the_empty_pattern() {
        assert!(PreparedPattern::prepare("").is_ok());
        match PreparedPattern::prepare("([") {
            Err(e) => assert_eq!(e.pattern, "([", "must name the pattern"),
            Ok(_) => panic!("an unclosed class must be rejected"),
        }
        // NUL-containing anchors never prune.
        assert_eq!(anchor(&PreparedPattern::prepare("a\\x00b").unwrap()), None);
    }

    #[test]
    fn ci_anchor_comes_from_the_folded_hir() {
        // A case-sensitive anchor would prune away real `-i` matches. Only
        // the fold-invariant bytes may anchor.
        let prepared = PreparedPattern::prepare_with("foo_bar", ci()).unwrap();
        assert_eq!(anchor(&prepared), Some(b"_".as_slice()));
        assert_eq!(
            anchor(&PreparedPattern::prepare_with("printk", ci()).unwrap()),
            None
        );
        // The case-sensitive compile keeps the whole literal.
        assert_eq!(
            anchor(&PreparedPattern::prepare("printk").unwrap()),
            Some(b"printk".as_slice())
        );
    }

    #[test]
    fn ci_fold_plan_exists_only_for_concat_shapes() {
        assert!(
            PreparedPattern::prepare_with("HscEnv", ci())
                .unwrap()
                .fold()
                .is_some()
        );
        assert!(
            PreparedPattern::prepare_with("foo|bar", ci())
                .unwrap()
                .fold()
                .is_none()
        );
        assert!(
            PreparedPattern::prepare_with("a+b", ci())
                .unwrap()
                .fold()
                .is_none()
        );
        // A case-sensitive compile never plans one.
        assert!(PreparedPattern::prepare("HscEnv").unwrap().fold().is_none());
        // The empty pattern has no case; invalid stays loud on both paths.
        assert!(
            PreparedPattern::prepare_with("", ci())
                .unwrap()
                .fold()
                .is_none()
        );
        assert!(PreparedPattern::prepare_with("([", ci()).is_err());
    }

    #[test]
    fn an_automaton_plan_replaces_only_a_short_anchor() {
        // Anchorless and short-anchor shapes plan a walk.
        for pattern in ["Int(32|64)#", "[A-Z][a-z]+Env", "(foo|bar)Baz", "\\d{4,}px"] {
            let prepared = PreparedPattern::prepare(pattern).unwrap();
            assert!(prepared.automaton().is_some(), "{pattern:?} must plan");
        }
        // A longer anchor defers its plan; a nullable pattern prunes nothing;
        // `\\d{4,}` ends on any of 74 bytes.
        for pattern in [
            "stg_[a-z]+_info",
            "printk",
            "GHC\\.[A-Z][a-z]+\\.Types",
            "a*",
            "\\d{4,}",
        ] {
            let prepared = PreparedPattern::prepare(pattern).unwrap();
            assert!(prepared.automaton().is_none(), "{pattern:?} must not plan");
        }
        // The fold walk is cheaper where it exists.
        let folded = PreparedPattern::prepare_with("HscEnv", ci()).unwrap();
        assert!(folded.fold().is_some() && folded.automaton().is_none());
        // Nothing narrows a nullable anchorless pattern.
        assert!(!narrows(&PreparedPattern::prepare("a*").unwrap()));
        assert!(narrows(
            &PreparedPattern::prepare("[A-Z][a-z]+Env").unwrap()
        ));
    }

    #[test]
    fn a_long_anchor_defers_its_plan() {
        for pattern in [
            "union[ \\t]+\\{",
            "typedef[ \\t]+struct",
            "import GHC\\.(Core|Stg|Cmm)\\.[\\w.]+",
        ] {
            let prepared = PreparedPattern::prepare(pattern).unwrap();
            assert!(prepared.automaton().is_none(), "{pattern:?}");
            let plan = deferred(&prepared).unwrap_or_else(|| panic!("{pattern:?} must defer"));
            assert!(!plan.built());
            let first = plan.plan().expect("plans") as *const RegexPlan;
            assert!(std::ptr::eq(first, plan.plan().unwrap()) && plan.built());
        }
        // Literals, patterns whose only runs holding the anchor are lone
        // literals, and a fold plan get none.
        // A run without the anchor would locate more than the anchor does.
        for pattern in [
            "printk",
            "module_platform_driver\\(",
            "stg_\\w+_info",
            "\\{-# INLINE \\w+ #-\\}",
            "import qualified \\w+ [a-z]",
            "instance Outputable \\w+ where[ \\t]",
            "import qualified \\w+\\.\\w+ as [A-Z]",
        ] {
            assert!(
                deferred(&PreparedPattern::prepare(pattern).unwrap()).is_none(),
                "{pattern:?}"
            );
        }
        let folded = PreparedPattern::prepare_with("x____y", ci()).unwrap();
        assert!(folded.fold().is_some() && anchor(&folded) == Some(b"____".as_slice()));
        assert!(deferred(&folded).is_none());
    }

    #[test]
    fn literal_only_for_plain_ascii_literals() {
        let lit = |p: &str, mode| {
            literal(&PreparedPattern::prepare_with(p, mode).unwrap()).map(<[u8]>::to_vec)
        };
        let plain = MatchMode::default();
        assert_eq!(
            lit("module_platform_driver\\(", plain),
            Some(b"module_platform_driver(".to_vec())
        );
        for p in [
            "aa",
            "abab",
            "caf\u{e9}",
            "a\nb",
            "a\x00b",
            "printk+",
            "(printk)",
            "^printk",
            "pr[i1]ntk",
        ] {
            assert_eq!(lit(p, plain), None, "{p:?}");
        }
        assert_eq!(lit("printk", ci()), None);
    }

    fn word() -> MatchMode {
        MatchMode {
            word: true,
            ..MatchMode::default()
        }
    }

    fn line() -> MatchMode {
        MatchMode {
            line: true,
            ..MatchMode::default()
        }
    }

    #[test]
    fn word_and_line_rules_keep_the_prune_but_drop_the_exact_count() {
        for mode in [word(), line()] {
            let p = PreparedPattern::prepare_with("foo", mode).unwrap();
            // The bare literal still narrows, but it is no longer the answer.
            assert_eq!(anchor(&p), Some(&b"foo"[..]));
            assert_eq!(literal(&p), None);
            let p = PreparedPattern::prepare_with("Int(32|64)#", mode).unwrap();
            assert!(p.automaton().is_some());
        }
        let p = PreparedPattern::prepare_with("foo", MatchMode::default()).unwrap();
        assert_eq!(literal(&p), Some(&b"foo"[..]));
    }

    #[test]
    fn count_follows_the_wrapped_pattern() {
        let n = |pattern: &str, mode: MatchMode, raw: &[u8]| {
            PreparedPattern::prepare_with(pattern, mode)
                .unwrap()
                .count(raw)
        };
        assert_eq!(n("foo", word(), b"foobar foo"), 1);
        assert_eq!(n("foo", MatchMode::default(), b"foobar foo"), 2);
        // A pattern that ends with a non-word character needs only a
        // non-word character after it.
        assert_eq!(n("foo-", word(), b"foo-bar\nfoo- x"), 1);
        assert_eq!(n("-foo", word(), b"x-foo -foo"), 1);
        // Unicode words: the accent is a word character.
        assert_eq!(n("caf", word(), "caf\u{e9} caf".as_bytes()), 1);
        assert_eq!(n("foo", line(), b"foo\nfoo bar\nfoo\n"), 2);
        // The line rule wins when both are set.
        let both = MatchMode {
            word: true,
            line: true,
            ..MatchMode::default()
        };
        assert_eq!(n("foo", both, b"foo\nfoo bar\n"), 1);
        // The empty pattern under -x counts the empty lines only.
        assert_eq!(n("", line(), b"a\n\nb\n\nc"), 2);
        assert_eq!(n("", MatchMode::default(), b"a\n\nb\n"), 3);
    }

    #[test]
    fn the_wrap_is_built_from_the_parse_not_the_text() {
        // Wrapping the text would let this compile, and a comment under
        // (?x) would swallow the closing parenthesis.
        assert!(PreparedPattern::prepare_with("a)(b", word()).is_err());
        let p = PreparedPattern::prepare_with("(?x) foo # a comment", word()).unwrap();
        assert_eq!(p.count(b"foo foobar"), 1);
    }

    #[test]
    fn count_is_non_overlapping_while_occurrences_overlap() {
        let prepared = PreparedPattern::prepare("aa").unwrap();
        assert_eq!(prepared.count(b"aaaa"), 2);
        let n = |hay: &[u8], needle: &[u8]| {
            count_overlapping(hay, &memchr::memmem::Finder::new(needle))
        };
        assert_eq!(n(b"aaaa", b"aa"), 3);
        assert_eq!(n(b"aaaa", b"a"), 4);
        assert_eq!(n(b"", b"a"), 0);
        assert_eq!(n(b"a", b""), 0);
        assert_eq!(n(b"ab", b"abc"), 0);
        assert_eq!(n(b"printk\nprintkprintk\0a", b"kp"), 1);
        assert_eq!(n(b"aba\0a\0a", b"\0a"), 2);
    }
}
