//! Ignore rules of a checkout as watchman glob terms.
//!
//! Each term covers what lies strictly below an ignored match, so anything a
//! term hides is also ignored by the walk. Ambiguous patterns (character
//! classes, braces, backslashes, whitespace, NUL, partial `**`) get no term; any
//! `!` negation line in a file that is read, unreadable file, or count past
//! [`MAX_TERMS`] leaves no terms so watchman keeps reporting in full. The caller
//! decides which ignore files are read (see `fmgrep_index::walk::prune_terms`).

use std::path::Path;

use serde_json::{Value, json};

/// Exact basenames of directory-level ignore files besides `.git/info/exclude`.
pub const IGNORE_FILES: [&str; 3] = [".gitignore", ".ignore", ".rgignore"];

/// Maximum number of terms kept per checkout; beyond this, none are kept.
pub const MAX_TERMS: usize = 64;

/// Terms kept in a record's `extra["prune"]`; empty when absent or empty.
pub fn kept(extra: &Value) -> Vec<String> {
    let terms = extra.get("prune").and_then(Value::as_array);
    let strings = terms.into_iter().flatten().filter_map(Value::as_str);
    strings.map(str::to_owned).collect()
}

/// Watchman expression for paths that `terms` hide, excluding ignore files
/// case-insensitively so rule edits stay reported; `None` when `terms` is
/// empty.
pub fn exclude(terms: &[String]) -> Option<Value> {
    if terms.is_empty() {
        return None;
    }
    let mut any = vec![json!("anyof")];
    for t in terms {
        any.push(json!(["match", t, "wholename", {"includedotfiles": true}]));
    }
    Some(json!([
        "allof",
        ["not", ["iname", IGNORE_FILES, "basename"]],
        any
    ]))
}

/// Whether `name` is an ignore-file basename (case-sensitive, matching the walk).
pub fn is_ignore_file(name: &str) -> bool {
    IGNORE_FILES.contains(&name)
}

/// UTF-8 lines of an ignore file up to the first non-UTF-8 line, stripping a
/// trailing `\r` from each (as `BufReader::lines` does) and leading UTF-8 BOMs
/// from the first line (matching `GitignoreBuilder::add`).
fn rule_lines(text: &[u8]) -> impl Iterator<Item = &str> {
    let mut lines = text
        .split(|&b| b == b'\n')
        .map_while(|l| std::str::from_utf8(l).ok())
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .fuse();
    let first = lines.next().map(|l| l.trim_start_matches('\u{feff}'));
    first.into_iter().chain(lines)
}

/// Whether the filesystems of this platform fold case, so that the walk opens
/// `.Gitignore` as `.gitignore`. Elsewhere it opens neither.
pub const FOLDS_CASE: bool = cfg!(any(target_os = "macos", windows));

/// Canonical basename for a possible ignore file. Lookups use this spelling
/// so the filesystem decides whether it aliases the name that watchman saw.
pub fn ignore_file_basename(name: &str) -> Option<&'static str> {
    ignore_file_basename_on(name, FOLDS_CASE)
}

/// [`ignore_file_basename`] on a filesystem that folds case, or not.
fn ignore_file_basename_on(name: &str, folds: bool) -> Option<&'static str> {
    IGNORE_FILES
        .into_iter()
        .find(|f| *f == name || (folds && f.eq_ignore_ascii_case(name)))
}

/// Collect and translate `.git/info/exclude`, `global_excludes`, and the
/// checkout-relative ignore files `names` under `top`. Returns `None` if
/// `exclude` is unknown, any file cannot be read, a checkout-relative ignore
/// file is a symlink, any `!` negation appears in a file, or more than
/// [`MAX_TERMS`] unique terms result.
pub fn collect(
    top: &Path,
    names: &[String],
    exclude: Option<&str>,
    global_excludes: Option<&Path>,
) -> Option<Vec<String>> {
    let read = |path: &Path| match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    let mut files = vec![(String::new(), read(Path::new(exclude?))?)];
    if let Some(global) = global_excludes {
        files.push((String::new(), read(global)?));
    }
    for name in names {
        let (dir, base) = name.rsplit_once('/').unwrap_or(("", name));
        if let Some(base) = ignore_file_basename(base)
            && !name.starts_with(".git/")
            && !name.contains("/.git/")
        {
            let path = top.join(dir).join(base);
            // A write to a symlink's target need not report the ignore-file
            // name that triggers a refresh. The two external inputs above
            // are stamped separately and follow symlinks.
            match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => files.push((dir.to_owned(), read(&path)?)),
                // Neither the walk nor git reads a directory of that name.
                Ok(meta) if meta.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return None,
            }
        }
    }
    translate(files.iter().map(|(d, t)| (d.as_str(), t.as_slice())))
}

/// Translate `(dir, bytes)` ignore files into sorted, deduplicated watchman
/// terms relative to the checkout root.
pub fn translate<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Option<Vec<String>> {
    let mut terms = Vec::new();
    for (dir, text) in files {
        let plain = !dir.contains(['*', '?', '[', ']', '{', '}', '\\']);
        for line in rule_lines(text) {
            if line.starts_with('!') {
                return None;
            }
            if plain && let Some(term) = line_term(dir, line) {
                terms.push(term);
            }
        }
    }
    terms.sort_unstable();
    terms.dedup();
    (terms.len() <= MAX_TERMS).then_some(terms)
}

/// Translate one ignore line from `dir` into a watchman glob covering what lies
/// strictly below a match.
fn line_term(dir: &str, line: &str) -> Option<String> {
    if line.is_empty()
        || line.starts_with('#')
        || line.contains(|c: char| c.is_whitespace() || "[]{}\\\0".contains(c))
    {
        return None;
    }
    let body = line.strip_suffix('/').unwrap_or(line);
    let (rooted, body) = match body.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let names: Vec<&str> = body.split('/').collect();
    let whole = |n: &&str| *n == "**";
    let bad = names
        .iter()
        .any(|n| n.is_empty() || (n.contains("**") && !whole(n)));
    if bad || body == "**" || (names.last().is_some_and(whole) && line.ends_with('/')) {
        return None;
    }
    let below = if names.last().is_some_and(whole) {
        ""
    } else {
        "/**"
    };
    let at = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    match rooted || names.len() > 1 {
        true => Some(format!("{at}{body}{below}")),
        false => Some(format!("{at}**/{body}{below}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(dir: &str, line: &str) -> Option<Vec<String>> {
        translate([(dir, line.as_bytes())])
    }

    /// A case variant is an ignore file only where the filesystem folds case:
    /// elsewhere neither the walk nor git reads `.Gitignore`.
    #[test]
    fn a_case_variant_is_an_ignore_file_only_where_case_folds() {
        assert_eq!(
            ignore_file_basename_on(".Gitignore", true),
            Some(".gitignore")
        );
        assert_eq!(ignore_file_basename_on("src.IGNORE", true), None);
        assert_eq!(ignore_file_basename_on(".Gitignore", false), None);
        assert_eq!(ignore_file_basename_on(".RgIgnore", false), None);
        assert_eq!(
            ignore_file_basename_on(".rgignore", false),
            Some(".rgignore")
        );
        assert_eq!(ignore_file_basename(".Gitignore").is_some(), FOLDS_CASE);
    }

    #[test]
    fn translation_rules_and_limits() {
        let eq = |d, l, t: &str| assert_eq!(one(d, l), Some(vec![t.into()]), "{d:?} {l:?}");
        eq("", "out/", "**/out/**");
        eq("", "out", "**/out/**");
        eq("", "/bazel-out", "bazel-out/**");
        eq("", "/target/", "target/**");
        eq("", "/bazel-*", "bazel-*/**");
        eq("", "a/b/", "a/b/**");
        eq("", "**/build/", "**/build/**");
        eq("", "out/**", "out/**");
        eq("", "*.o", "**/*.o/**");
        eq("sub", "out/", "sub/**/out/**");
        eq("sub/deep", "/x", "sub/deep/x/**");
        eq("", "out/\r", "**/out/**");
        let bad = "[ab]/|a{b,c}|a\\ b|a**b|a b|a\rb|out\u{b}|out\u{c}|out\u{a0}|out\t|a\0b||# out/|**|a//b|/|***|out/**/";
        for line in bad.split('|') {
            assert_eq!(one("", line), Some(Vec::new()), "{line:?}");
        }
        assert_eq!(one("a[b", "out/"), Some(Vec::new()));
        let want = vec!["**/out/**".into(), "**/target/**".into()];
        assert_eq!(
            translate([("", &b"[ab]/\nout/\ntarget/\n"[..])]),
            Some(want)
        );
        for (t, w) in [
            (&b"\xff\nout/\n"[..], None),
            (b"[ab]/\nout/\n\xff\ntarget/\n", Some("**/out/**")),
            (b"out/\n\xff\n!keep\n", Some("**/out/**")),
            (b"\xEF\xBB\xBF\xEF\xBB\xBFout/\n", Some("**/out/**")),
            (b"out/\n\xC3", Some("**/out/**")),
        ] {
            assert_eq!(
                translate([("", t)]),
                Some(w.map(str::to_owned).into_iter().collect()),
                "{t:?}"
            );
        }
        for text in [&b"out/\n!out/keep/\n"[..], b"\xEF\xBB\xBF!x\n", b"a b\n!\n"] {
            assert_eq!(translate([("", b"build/\n".as_slice()), ("d", text)]), None);
        }
        let lines = |n| {
            (0..n)
                .map(|i| format!("d{i}/\nd{}/\n", i % 3))
                .collect::<String>()
        };
        assert_eq!(one("", &lines(MAX_TERMS)).map(|t| t.len()), Some(MAX_TERMS));
        assert_eq!(one("", &lines(MAX_TERMS + 1)), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_ignore_file_leaves_no_terms() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::write(top.join("rules"), "out/\n").unwrap();
        std::os::unix::fs::symlink("rules", top.join(".gitignore")).unwrap();
        let exclude = top.join("exclude");
        assert_eq!(
            collect(top, &[".gitignore".into()], exclude.to_str(), None),
            None
        );
    }

    #[test]
    fn files_are_read_from_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("a/.git")).unwrap();
        let write = |p, c| std::fs::write(top.join(p), c).unwrap();
        write("a/.ignore", "gen/\n");
        write("a/.git/.gitignore", "!x\n");
        write("exclude", "/local\n");
        write("global", "cache/\n");
        write(".gitignored", "caps/\n!caps/keep\n");
        std::fs::create_dir_all(top.join("d/.gitignore")).unwrap();
        let ex = top.join("exclude").display().to_string();
        let gl = top.join("global");
        let names = [
            "a/.ignore",
            "a/.git/.gitignore",
            "gone/.gitignore",
            ".gitignored",
            "d/.gitignore",
        ]
        .map(str::to_owned);
        assert_eq!(
            collect(top, &names, Some(&ex), Some(&gl)).unwrap(),
            ["**/cache/**", "a/**/gen/**", "local/**"]
        );
        assert!(collect(top, &names, Some(&ex), None).is_some());
        assert_eq!(collect(top, &names, None, Some(&gl)), None);
        assert_eq!(
            collect(top, &names, Some(&top.display().to_string()), None),
            None
        );
        write("global", "!cache/\n");
        assert_eq!(collect(top, &names, Some(&ex), Some(&gl)), None);
        write("exclude", "!local\n");
        assert_eq!(collect(top, &names, Some(&ex), None), None);
    }

    #[test]
    fn kept_and_exclude_build_watchman_filter() {
        assert_eq!(kept(&json!({})), Vec::<String>::new());
        assert_eq!(kept(&json!({"prune": null})), Vec::<String>::new());
        assert_eq!(kept(&json!({"prune": []})), Vec::<String>::new());
        let terms = kept(&json!({"prune": ["**/out/**", "target/**"]}));
        assert_eq!(terms, ["**/out/**", "target/**"]);
        assert_eq!(exclude(&[]), None);
        assert_eq!(
            exclude(&terms),
            Some(json!([
                "allof",
                ["not", ["iname", [".gitignore", ".ignore", ".rgignore"], "basename"]],
                [
                    "anyof",
                    ["match", "**/out/**", "wholename", {"includedotfiles": true}],
                    ["match", "target/**", "wholename", {"includedotfiles": true}],
                ]
            ]))
        );
    }
}
