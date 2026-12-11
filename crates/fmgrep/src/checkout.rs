//! A search through a server from a git checkout: whether the checkout
//! can be compared with the served commit (the VCS commit that the
//! server's index was built from), and the one fallback when it cannot:
//! the server's answer alone, with one warning that says why.

use std::path::{Path, PathBuf};

use crate::diagnostic::Diagnostic;
use crate::remote::Server;
use crate::vcs;
use crate::vcs::{Value, Values};
use crate::wire::{MAX_SKIP, ServeStatus};

#[cfg(test)]
mod tests;

/// How a search through a server treats the client's checkout.
pub enum Plan {
    /// As the server answers: the server serves no commit, and the cwd is
    /// in no checkout, or in the tree of a files-layout server.
    Plain,
    /// The server's answer alone, and a warning: local changes are ignored,
    /// for this reason.
    Degraded(String),
    /// The checkout at `top` holds the served commit `commit`.
    Checkout { top: PathBuf, commit: String },
    /// The server's answer alone, with no warning: `--ignore-local-changes`
    /// asks for it, and nothing about the checkout is looked at but its top.
    Ignored,
}

/// The global excludes file's path, read from git's config once per process.
pub fn global_excludes() -> Option<PathBuf> {
    static PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(ignore::gitignore::gitconfig_excludes_path)
        .clone()
}

/// The top of the work tree that holds `dir`, as git finds it.
pub fn top(dir: &Path) -> Option<PathBuf> {
    vcs::Repo::discover(dir).map(|r| r.top().to_path_buf())
}

/// A commit id as people read it: its first 7 hex digits; all of it when
/// those are not 7 characters.
pub fn short(id: &str) -> &str {
    id.get(..id.len().min(7)).unwrap_or(id)
}

/// Whether a served commit of `vcs` and `id` is a git commit by its full
/// id: 40 lowercase hex digits (SHA-1) or 64 (SHA-256). Only such an id
/// goes to git: a ref such as `HEAD` names whatever it points to here.
pub(crate) fn git_commit(vcs: &str, id: &str) -> bool {
    vcs == "git" && full_id(id)
}

/// Whether `id` is a full git commit id: 40 or 64 lowercase hex digits.
pub fn full_id(id: &str) -> bool {
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    matches!(id.len(), 40 | 64) && id.bytes().all(hex)
}

/// The commit that a pin keeps for `status`: its served commit, when it is
/// a git commit by its full id; else none.
pub fn pin_of(status: &ServeStatus) -> Option<&str> {
    let commit = status.commit.as_ref()?;
    git_commit(&commit.vcs, &commit.id).then_some(commit.id.as_str())
}

/// What follows "reports no served commit": why the server serves none,
/// when it says. A `store_docs` index gives the reason that its build
/// had; a files layout never has a commit; an index of neither (made by
/// hand) says nothing.
fn why_none(status: &ServeStatus) -> String {
    match (status.store_docs, &status.why_no_commit) {
        (_, Some(why)) => format!(": {why}"),
        (false, None) => ": only a --store-docs index records one".to_owned(),
        (true, None) => String::new(),
    }
}

/// How a search from canonical `cwd` through `server`, of `status`, treats
/// the checkout.
pub fn plan(server: &Server, status: &ServeStatus, cwd: &Path) -> Plan {
    let top = top(cwd);
    let Some(commit) = &status.commit else {
        // A files-layout server reads the files of its tree, so a search
        // from inside that tree gets them as they are now. Stored docs
        // ignore the edits made since the index, in every checkout.
        let served = !status.store_docs
            && std::fs::canonicalize(&status.root).is_ok_and(|t| cwd.starts_with(t));
        return match (served, top) {
            (false, Some(_)) => Plan::Degraded(format!(
                "{server} reports no served commit{}",
                why_none(status)
            )),
            _ => Plan::Plain,
        };
    };
    let Some(top) = top else {
        return Plan::Degraded(format!("{} is in no git checkout", cwd.display()));
    };
    if !git_commit(&commit.vcs, &commit.id) {
        return Plan::Degraded(format!(
            "{server} reports a served commit that is not a git commit id"
        ));
    }
    let id = &commit.id;
    // A record of this checkout against the commit was saved after git
    // compared them: the checkout has it.
    let has = match crate::source::recorded(&top, &crate::source::Of::commit(id)) {
        true => Ok(true),
        false => vcs::has_commit(&top, id),
    };
    match has {
        Ok(true) => Plan::Checkout {
            top,
            commit: id.clone(),
        },
        Ok(false) => Plan::Degraded(format!(
            "this checkout does not have the served commit {}; run git fetch origin {id}, unless \
             this is another repository",
            short(id)
        )),
        Err(why) => Plan::Degraded(why),
    }
}

/// What the caller already has of git's answers, so that git is not asked
/// again: the settings it listed (`git config --list --show-origin -z`) and
/// the path it gave for `info/exclude`.
#[derive(Default)]
pub struct Held<'a> {
    pub listed: Option<&'a [u8]>,
    pub exclude: Option<&'a str>,
}

/// The skip list of the checkout at `top` against the served commit
/// `commit`: every path where the checkout differs from it, as git says
/// (`d/` for an untracked directory), ascending; and the digest of what
/// its index holds, from [`tracked`]. Else why the checkout cannot be
/// compared: the reason of the warning.
pub fn changes(
    top: &Path,
    commit: &str,
    held: Held,
    left_out: &mut Vec<Diagnostic>,
) -> Result<(Vec<String>, String), String> {
    let (status, noted) = vcs::noted(
        top,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--no-renames",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )?;
    let (mut head, mut skip) = (None, Vec::new());
    for r in vcs::records(&status) {
        let r = std::str::from_utf8(r).map_err(|_| "a changed path is not UTF-8".to_owned())?;
        if let Some(oid) = r.strip_prefix("# branch.oid ") {
            head = Some(oid.to_owned());
            continue;
        }
        if r.starts_with("# ") {
            continue;
        }
        // An ordinary change's third field says whether it is a submodule.
        let path = vcs::status_path(r).ok_or_else(|| format!("git status printed {r:?}"))?;
        if r.starts_with('1') && r.split(' ').nth(2).is_some_and(|s| s.starts_with('S')) {
            return Err(format!("the checkout holds a submodule ({path})"));
        }
        skip.push(path.to_owned());
    }
    match head.as_deref() {
        Some("(initial)") | None => return Err("the checkout has no commit yet".to_owned()),
        Some(h) if h != commit => skip.extend(committed(top, commit, h)?),
        Some(_) => {}
    }
    let (digest, attrs_as_tracked, has_attrs) = tracked_info(top)?;
    converts(top, held.listed, &skip, attrs_as_tracked, has_attrs, commit)?;
    // An ignore file that differs can change which files of its directory
    // an index holds: the whole directory is searched here. So is a path
    // that is a directory now, as a tracked file replaced by one: git
    // lists none of the files in it.
    let governed: Vec<String> = (skip.iter())
        .filter_map(|p| crate::walk::ignore_file_dir(p))
        .map(|dir| format!("{dir}/"))
        .collect();
    let dirs: Vec<String> = (skip.iter())
        .filter(|p| !p.ends_with('/') && lstat(top, p).is_some_and(|m| m.is_dir()))
        .map(|p| format!("{p}/"))
        .collect();
    skip.extend(governed);
    skip.extend(dirs);
    outer_ignores(top)?;
    // Tracked files that the client's own excludes ignore are left out of
    // its part when it resolves the list, as its index would leave them.
    skip.extend(excluded(top, held.exclude)?);
    skip.sort_unstable();
    skip.dedup();
    if skip.len() > MAX_SKIP {
        return Err(over(skip.len(), commit));
    }
    // Git lists none of the untracked files in a directory it cannot open,
    // and says so only here. A tracked file in it is not listed either, and
    // git says nothing of it: the server's copy answers.
    left_out.extend(unopened(&noted, &skip));
    Ok((skip, digest))
}

/// The entries for git's stderr `noted` that the client passes on: each
/// directory git could not open, unless it is below a directory of the
/// skip list `skip`, whose walk names it itself.
fn unopened(noted: &str, skip: &[String]) -> Vec<Diagnostic> {
    const PREFIX: &str = "warning: could not open directory ";
    let mut out = Vec::new();
    let mut lines = noted.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix(PREFIX) else {
            continue;
        };
        // Git writes the name as it is, a newline included: the warning
        // goes on to the line that holds the reason.
        let mut record = rest.to_owned();
        while !record.contains("': ")
            && let Some(more) = lines.next_if(|l| !l.starts_with(PREFIX))
        {
            record.push('\n');
            record.push_str(more);
        }
        let Some((dir, why)) = record.strip_prefix('\'').and_then(|r| r.rsplit_once("': ")) else {
            out.push(Diagnostic::Git(format!(
                "could not open directory {record}"
            )));
            continue;
        };
        if skip
            .iter()
            .any(|d| d == "/" || (d.ends_with('/') && dir.starts_with(d.as_str()) && dir != d))
        {
            continue;
        }
        out.push(Diagnostic::Unopened {
            dir: dir.to_owned(),
            why: why.to_owned(),
        });
    }
    out
}

/// The paths where commit `head` differs from the served commit `commit`,
/// in either direction: `git diff-tree -r --raw --no-renames`. A
/// submodule on either side refuses.
fn committed(top: &Path, commit: &str, head: &str) -> Result<Vec<String>, String> {
    let out = vcs::git(
        top,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-renames",
            commit,
            head,
        ],
    )?;
    let mut paths = Vec::new();
    let mut records = vcs::records(&out);
    // `:<mode> <mode> <oid> <oid> <status>`, then the path.
    while let (Some(meta), Some(path)) = (records.next(), records.next()) {
        let path = std::str::from_utf8(path).map_err(|_| "a changed path is not UTF-8")?;
        let modes = String::from_utf8_lossy(meta);
        if modes
            .split(' ')
            .take(2)
            .any(|m| m.trim_start_matches(':') == "160000")
        {
            return Err(format!("the checkout holds a submodule ({path})"));
        }
        paths.push(path.to_owned());
    }
    Ok(paths)
}

/// The reason of a checkout that differs in more than [`MAX_SKIP`] files.
pub fn over(n: usize, commit: &str) -> String {
    format!(
        "{n} files differ from the served commit {}; the limit is {MAX_SKIP}",
        short(commit)
    )
}

/// Refuse a checkout whose index hides changes from git status
/// (assume-unchanged or skip-worktree entries), or that holds a submodule.
/// Else the digest of what a search needs from the index (16 hex digits
/// over the tag, mode and path of each entry, and the blob of each
/// `.gitattributes`), whether every directory's `.gitattributes` on disk
/// matches what is tracked, and whether any `.gitattributes` is tracked.
/// Staging a changed file, or a commit, leaves the digest as it was; it
/// moves with the set of tracked paths, a mode or a tag.
pub fn tracked_info(top: &Path) -> Result<(String, bool, bool), String> {
    let repo = vcs::Repo::discover(top).ok_or_else(|| vcs::no_repo(top))?;
    let mut hidden = 0;
    let mut digest = crate::source::FNV_BASIS;
    let mut dirs = std::collections::HashSet::from([String::new()]);
    let (mut attrs, mut last) = (std::collections::HashSet::new(), Vec::new());
    repo.tracked(|entry| {
        hidden += usize::from(entry.hidden());
        if entry.is_submodule() {
            let path = String::from_utf8_lossy(entry.path);
            return Err(format!("the checkout holds a submodule ({path})"));
        }
        let name = entry.path.rsplit(|&b| b == b'/').next();
        let oid = if name == Some(b".gitattributes") {
            attrs.insert(String::from_utf8_lossy(entry.path).into_owned());
            entry.oid
        } else {
            ""
        };
        if let Some(i) = entry.path.iter().rposition(|&b| b == b'/')
            && entry.path[..i] != last[..]
        {
            last = entry.path[..i].to_vec();
            let mut dir = String::from_utf8_lossy(&last).into_owned();
            while dirs.insert(dir.clone()) {
                let Some(i) = dir.rfind('/') else { break };
                dir.truncate(i);
            }
        }
        let tag = [entry.tag];
        for part in [
            &tag[..],
            entry.mode.as_bytes(),
            oid.as_bytes(),
            entry.path,
            b"\0",
        ] {
            digest = crate::source::fnv_with(digest, part);
        }
        Ok(())
    })?;
    match hidden {
        0 => {
            // Parents first, each looked at once: a symlink, or anything
            // that is not a directory, hides what lies below it.
            let mut sorted: Vec<&String> = dirs.iter().collect();
            sorted.sort_unstable();
            let mut real = std::collections::HashSet::new();
            let ok = sorted.into_iter().all(|d| {
                let parent = d.rsplit_once('/').map_or("", |(p, _)| p);
                let at = top.join(d);
                let is_real = d.is_empty()
                    || real.contains(parent)
                        && std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir());
                if is_real {
                    real.insert(d.as_str());
                }
                let present =
                    is_real && std::fs::symlink_metadata(at.join(".gitattributes")).is_ok();
                let f = if d.is_empty() {
                    ".gitattributes".into()
                } else {
                    format!("{d}/.gitattributes")
                };
                !d.contains('\u{fffd}') && present == attrs.contains(&f)
            });
            Ok((format!("{digest:016x}"), ok, !attrs.is_empty()))
        }
        n => Err(format!(
            "git hides changes to {n} file{} (assume-unchanged or skip-worktree)",
            crate::verbose::plural(n)
        )),
    }
}

/// Refuse a checkout whose files git converts between the work tree and
/// the index (line endings, `ident`, an encoding, a filter that cleans or
/// smudges), so that they can differ from their blobs when git status says
/// they do not; or a sparse one. What applies is worked out in process, as
/// git does it: the value of a setting that wins, and the attributes of
/// the tracked files, from every attributes file; git is asked only for
/// what cannot be told that way. Two conversions pass: one that changes nothing (`text`
/// where the checkout form of a text file is its blob), and `eol=crlf`
/// when only the commit's `.gitattributes` files set it, so that every
/// clone writes the same bytes. `skip`: the paths that differ from the
/// served `commit`; `attrs_as_tracked`: every `.gitattributes` on disk is
/// tracked, and every tracked one is on disk.
pub fn converts(
    top: &Path,
    held: Option<&[u8]>,
    skip: &[String],
    attrs_as_tracked: bool,
    has_attrs: bool,
    commit: &str,
) -> Result<(), String> {
    // Git's settings, as git lists them: once, unless the caller has them.
    let own;
    let listed = match held {
        Some(listed) => Some(listed),
        // No setting at all is an answer: git's defaults.
        None => {
            own = vcs::listed(top)?;
            Some(&own[..])
        }
    };
    // The value that wins: `true`, `false` (also when unset) or a string.
    let get = |key: &str| -> Result<String, String> {
        let key_in = key.to_ascii_lowercase();
        if let Some(value) = listed.and_then(|l| vcs::bool_or_str(&vcs::values(l, &key_in))) {
            return Ok(value);
        }
        let args = [
            "config",
            "--type=bool-or-str",
            "--default=false",
            "--get",
            key,
        ];
        vcs::line(vcs::git(top, &args)?)
    };
    if get("core.sparseCheckout")? == "true" {
        return Err("the checkout is sparse (core.sparseCheckout)".to_owned());
    }
    let converts = |what: String| Err(format!("git converts files ({what})"));
    // `true` makes a clean clone hold CRLF where the commit holds LF.
    // `input` converts a file only on its way to the index, as `eol=lf`
    // does: the clone holds the blobs' bytes.
    if get("core.autocrlf")? == "true" {
        return converts("core.autocrlf=true".to_owned());
    }
    let listed = listed.ok_or("cannot read git's settings")?;
    let names = vcs::filter_names(listed);
    let repo = vcs::Repo::discover(top).ok_or_else(|| vcs::no_repo(top))?;
    let full = repo.attributes(listed, vcs::Files::All)?;
    for name in &names {
        let n = full.iter().filter(|(_, v)| v.filter.is(name)).count();
        if n > 0 {
            return converts(format!(
                "the filter {name} applies to {n} file{}",
                crate::verbose::plural(n)
            ));
        }
    }
    let crlf_native = crlf_native(&get)?;
    let attrs: Vec<&str> = (skip.iter().map(String::as_str))
        .filter(|p| p.rsplit('/').next() == Some(".gitattributes"))
        .collect();
    let found = match unfixed(
        &repo,
        listed,
        &full,
        skip,
        crlf_native,
        (!attrs.is_empty() || !attrs_as_tracked).then_some(&attrs[..]),
        has_attrs,
        commit,
        &get,
    )? {
        Some(found) => Some(found),
        // Any value of `working-tree-encoding`: every file but those where
        // it is unspecified.
        None => (full.iter())
            .find(|(_, v)| v.encoding != Value::Unspecified)
            .map(|(path, _)| (path.clone(), attribute(&full, path, crlf_native))),
    };
    match found {
        Some((path, attr)) => converts(format!("the attribute {attr} applies to {path}")),
        None => Ok(()),
    }
}

/// Whether a file with `text` is checked out with CRLF line endings:
/// `core.eol` says so, or unset it is the platform's. `eol=lf` converts
/// nothing on checkout, and git ignores `core.eol` under
/// `core.autocrlf=input` (`true` is refused before).
fn crlf_native(get: &dyn Fn(&str) -> Result<String, String>) -> Result<bool, String> {
    if get("core.autocrlf")?.eq_ignore_ascii_case("input") {
        return Ok(false);
    }
    Ok(match get("core.eol")?.to_ascii_lowercase().as_str() {
        "crlf" => true,
        v => cfg!(windows) && v != "lf",
    })
}

/// Whether git treats a file as binary: `-text`, or `-crlf` where `text` has
/// no recognized value. It reads no `eol` for it.
fn binary(v: &Values) -> bool {
    let text_known =
        matches!(v.text, Value::Set | Value::Unset) || v.text.is("auto") || v.text.is("input");
    v.text == Value::Unset || (!text_known && v.crlf == Value::Unset)
}

/// An explicit `eol` overrides the configured default. Without it, Git
/// uses the legacy `crlf` when `text` has no recognized value, and
/// checks out explicitly enabled or auto-detected text with the default.
fn crlf_attribute(v: &Values, crlf_native: bool) -> Option<(&'static str, &Value)> {
    if binary(v) {
        return None;
    }
    if v.eol.is("crlf") {
        return Some(("eol", &v.eol));
    }
    if !crlf_native || v.eol.is("lf") {
        return None;
    }
    match &v.text {
        Value::Set => Some(("text", &v.text)),
        Value::Unset => None,
        text if text.is("auto") => Some(("text", text)),
        text if text.is("input") => None,
        _ if v.crlf == Value::Set || v.crlf.is("auto") => Some(("crlf", &v.crlf)),
        _ => None,
    }
}

/// The attribute by which git converts a file of attributes `v` on
/// checkout, as an attributes file writes it (`ident`, `filter=up`,
/// `eol=crlf`): `ident`, a filter whose driver `filters` configures, an
/// encoding, or the line ending of [`crlf_attribute`]. None: the file is
/// checked out as its blob.
fn conversion(v: &Values, crlf_native: bool, filters: &[String]) -> Option<String> {
    let (name, value) = if v.ident == Value::Set {
        ("ident", &v.ident)
    } else if filters.iter().any(|f| v.filter.is(f)) {
        ("filter", &v.filter)
    } else if let Some(line_ending) = crlf_attribute(v, crlf_native) {
        line_ending
    } else if !matches!(v.encoding, Value::Unspecified | Value::Unset) {
        ("working-tree-encoding", &v.encoding)
    } else {
        return None;
    };
    Some(match value {
        Value::Text(t) => format!("{name}={t}"),
        _ => name.to_owned(),
    })
}

/// Where `git check-attr` reads the attributes files.
#[derive(Clone, Copy)]
enum Source<'a> {
    Worktree,
    Tree(&'a str),
    Index,
}

/// What `git check-attr` says of each tracked file, for the attributes of
/// [`Values`], as git reads them for `source`: from the attributes files of
/// the work tree, of a tree, or of the index (what git reads for a file
/// missing from the work tree), with `info/attributes` and the global and
/// system files. None when git cannot say; an error where `--source`
/// fails (it needs git 2.40) and so does the temporary index that a git
/// before 2.40 can read the tree through.
fn check_attr(
    repo: &vcs::Repo,
    source: Source<'_>,
) -> Result<Option<Vec<(String, Values)>>, String> {
    let paths = tracked_list(repo)?;
    let ask = |head: &[&str], env: &[(&str, &str)]| {
        let mut args = vec!["check-attr"];
        args.extend(head);
        args.extend(["-z", "--stdin", "text", "eol", "crlf", "ident", "filter"]);
        args.push("working-tree-encoding");
        vcs::git_with_input(repo.top(), &args, env, &paths)
    };
    let got = match source {
        Source::Worktree => ask(&[], &[]),
        Source::Index => ask(&["--cached"], &[]),
        Source::Tree(tree) => ask(&["--source", tree], &[]).or_else(|_| {
            // A git before 2.40 has no `--source`: the tree as an index in
            // a temporary file answers alike, and the real index stays.
            let file = repo.path(&format!("fmgrep-attributes-{}", std::process::id()));
            let at = file.to_string_lossy();
            // Through `GIT_INDEX_FILE`, not `--index-output`, which takes the
            // lock of the real index and fails a `git add` that runs at once.
            let env = [("GIT_INDEX_FILE", &*at)];
            let out = vcs::git_with_input(repo.top(), &["read-tree", tree], &env, b"")
                .and_then(|_| ask(&["--cached"], &env));
            let _ = std::fs::remove_file(&file);
            out
        }),
    };
    let got = match got {
        Ok(got) => got,
        Err(why) => {
            return match source {
                Source::Tree(tree) => Err(format!(
                    "`git check-attr --source` (git 2.40) failed on {} ({why})",
                    short(tree)
                )),
                _ => Ok(None),
            };
        }
    };
    // Unlike Git's path lists, check-attr can have empty fields (`eol=`).
    let Some(all): Option<Vec<_>> = got
        .split_inclusive(|&byte| byte == 0)
        .map(|field| field.strip_suffix(b"\0"))
        .collect()
    else {
        return Ok(None);
    };
    let (files, rest) = all.as_chunks::<18>();
    if !rest.is_empty() || files.len() != vcs::records(&paths).count() {
        return Ok(None);
    }
    let value = |raw: &[u8]| match raw {
        b"set" => Value::Set,
        // Git prints both `-text` and `text=unset` as `unset`. Keep the
        // legacy fallback possible because the latter is an unrecognized
        // text value.
        b"unset" | b"unspecified" => Value::Unspecified,
        v => Value::Text(String::from_utf8_lossy(v).into_owned()),
    };
    let values = |f: &[&[u8]; 18]| Values {
        text: value(f[2]),
        eol: value(f[5]),
        crlf: value(f[8]),
        ident: value(f[11]),
        filter: value(f[14]),
        encoding: value(f[17]),
    };
    Ok(Some(
        (files.iter())
            .map(|f| (String::from_utf8_lossy(f[0]).into_owned(), values(f)))
            .collect(),
    ))
}

/// The first of the tracked files `full` (the attributes of those that have
/// any) whose conversion is not one that the commit alone fixes:
/// `eol=crlf` alone (no `ident`, `crlf` or unset `text`) when no
/// `.gitattributes` differs from the commit's, `attr.tree` and
/// `GIT_ATTR_SOURCE` are unset, `info/attributes` converts nothing (where a
/// `.gitattributes` differs, it holds no pattern), and the global and system
/// files change no answer. Where a `.gitattributes` differs,
/// the bytes on disk may have been written with the attributes of `commit`,
/// the index, or the client's HEAD before an attributes change was staged.
/// `git check-attr` reads each source, and `ls-tree` checks that the
/// commit's differing `.gitattributes` blobs are present. With
/// `attr.tree` or `GIT_ATTR_SOURCE` set, one more run reads that source.
/// Otherwise the attributes come from the files of the work tree.
#[allow(clippy::too_many_arguments)]
fn unfixed(
    repo: &vcs::Repo,
    listed: &[u8],
    full: &[(String, Values)],
    skip: &[String],
    crlf_native: bool,
    attrs: Option<&[&str]>,
    has_attrs: bool,
    commit: &str,
    get: &dyn Fn(&str) -> Result<String, String>,
) -> Result<Option<(String, String)>, String> {
    let from_tree = std::env::var_os("GIT_ATTR_SOURCE").is_some() || get("attr.tree")? != "false";
    let moved = attrs.is_some() || from_tree;
    let filters = &vcs::filter_names(listed);
    let dot = || Some((".gitattributes".to_owned(), attribute(&[], "", crlf_native)));
    // The first tracked file that `all` converts, and how: not one on the
    // skip list, which is read from the client's disk, whatever the bytes of
    // the commit's checkout were.
    let skipped: std::collections::HashSet<&str> = skip.iter().map(String::as_str).collect();
    let first = |all: &[(String, Values)]| {
        (all.iter())
            .filter(|(p, _)| !skipped.contains(p.as_str()))
            .find_map(|(p, v)| Some((p.clone(), conversion(v, crlf_native, filters)?)))
    };
    if from_tree {
        // Git reads the attributes of a tree, not of the work tree: it says
        // which tracked file that tree converts.
        match check_attr(repo, Source::Worktree)? {
            Some(all) if first(&all).is_none() => {}
            Some(all) => return Ok(first(&all)),
            None => return Ok(dot()),
        }
    }
    // Where a `.gitattributes` differs, any pattern in info/attributes may
    // stand for a conversion, by a macro of a file that no scan here follows.
    // Else the top `.gitattributes` is the commit's, on disk, and a macro of
    // a global or system file is caught by comparing the answers without them.
    let info = repo.path("info/attributes");
    let has_info = match moved {
        true => crate::served::has_pattern(&info),
        false => {
            let top = || {
                std::fs::read(repo.top().join(".gitattributes"))
                    .into_iter()
                    .collect()
            };
            crate::served::converts(&info, top)
        }
    };
    let hit = |v: &Values| v.ident == Value::Set || crlf_attribute(v, crlf_native).is_some();
    let named = |path: &str| Some((path.to_owned(), attribute(full, path, crlf_native)));
    let hits: Vec<&(String, Values)> = full.iter().filter(|(_, v)| hit(v)).collect();
    if hits.is_empty() {
        if moved {
            // Staging an attributes change can replace the index rules
            // without rewriting files materialized from a different HEAD.
            let head_is_served = repo
                .head()
                .is_ok_and(|head| head.id.as_deref() == Some(commit));
            let head = (!head_is_served).then_some(Source::Tree("HEAD"));
            for source in [Source::Tree(commit), Source::Index]
                .into_iter()
                .chain(head)
            {
                match check_attr(repo, source)? {
                    Some(all) if first(&all).is_none() => {}
                    Some(all) => return Ok(first(&all)),
                    None => return Ok(dot()),
                }
            }
            // info/attributes can hide a tree's original conversion.
            if has_info {
                return Ok(dot());
            }
            // Git reads an attributes file that a partial clone lacks as
            // empty; `ls-tree -l` prints `BAD` for its size, and fetches
            // nothing. `-l -z`, not `--format`, which git before 2.36 lacks;
            // paths in chunks, so that the argument list stays short; and
            // the pathspec variables of the environment overridden, so that
            // none of them clashes with the literal one.
            let env = [
                ("GIT_LITERAL_PATHSPECS", "1"),
                ("GIT_GLOB_PATHSPECS", "0"),
                ("GIT_NOGLOB_PATHSPECS", "0"),
                ("GIT_ICASE_PATHSPECS", "0"),
                ("GIT_NO_LAZY_FETCH", "1"),
            ];
            for chunk in attrs
                .filter(|a| !a.is_empty())
                .unwrap_or_default()
                .chunks(1000)
            {
                let mut args = vec!["ls-tree", "-l", "-z", commit, "--"];
                args.extend(chunk);
                let cannot = |why: &str| {
                    format!(
                        "cannot read the attributes of the served commit {} ({why})",
                        short(commit)
                    )
                };
                let out = vcs::git_with_input(repo.top(), &args, &env, b"")
                    .map_err(|why| cannot(&why))?;
                for record in vcs::records(&out) {
                    // `<mode> <type> <oid> <size>\t<path>`: the size of a blob that
                    // the clone lacks is `BAD`.
                    let Some(tab) = record.iter().position(|&b| b == b'\t') else {
                        continue;
                    };
                    if record[..tab].ends_with(b" BAD") {
                        let path = String::from_utf8_lossy(&record[tab + 1..]).into_owned();
                        return Err(cannot(&format!(
                            "{path} is not in this clone; `git cat-file blob {}:{path}` fetches it once",
                            short(commit)
                        )));
                    }
                }
            }
            return Ok(None);
        }
        if !has_attrs {
            return Ok(None);
        }
    } else {
        for (path, v) in &hits {
            let text = matches!(v.text, Value::Set | Value::Unspecified) || v.text.is("auto");
            if !text
                || !v.eol.is("crlf")
                || v.crlf != Value::Unspecified
                || v.ident != Value::Unspecified
            {
                return Ok(named(path));
            }
        }
    }
    let fallback = || named(hits.first().map_or(".gitattributes", |h| h.0.as_str()));
    // The answers without the global and system files.
    let off = repo.attributes(listed, vcs::Files::Own)?;
    let same = same_answers(&hits, &off);
    if moved || has_info || !same {
        return Ok(fallback());
    }
    let mut a: Vec<&str> = hits.iter().map(|(p, _)| p.as_str()).collect();
    let mut b: Vec<&str> = off
        .iter()
        .filter(|(_, v)| v.eol.is("crlf") && !binary(v))
        .map(|(p, _)| p.as_str())
        .collect();
    a.sort_unstable();
    b.sort_unstable();
    Ok(match (a == b, hits.is_empty(), b.first()) {
        (true, ..) => None,
        (false, true, Some(p)) => named(p),
        _ => fallback(),
    })
}

/// The paths of the tracked files, each followed by a NUL.
fn tracked_list(repo: &vcs::Repo) -> Result<Vec<u8>, String> {
    let mut files = Vec::new();
    repo.tracked(|e| {
        files.extend_from_slice(e.path);
        files.push(0);
        Ok(())
    })?;
    Ok(files)
}

/// Whether each of `hits` has the same answers in `own`, found by path (so
/// that a repository of 100k files, which has 100k hits when it sets
/// `eol=crlf` for all of them, costs 100k lookups, not a scan for each).
fn same_answers(hits: &[&(String, Values)], own: &[(String, Values)]) -> bool {
    let own: std::collections::HashMap<&str, &Values> =
        own.iter().map(|(p, v)| (p.as_str(), v)).collect();
    hits.iter().all(|(path, v)| {
        own.get(path.as_str()).is_some_and(|o| {
            (&o.text, &o.eol, &o.crlf, &o.ident) == (&v.text, &v.eol, &v.crlf, &v.ident)
        })
    })
}

/// The first attribute by which git converts the tracked file `path`, as
/// an attributes file writes it: `ident`, `text=auto`.
fn attribute(full: &[(String, Values)], path: &str, crlf_native: bool) -> String {
    let names = ["text", "eol", "crlf", "ident", "working-tree-encoding"];
    let v = full.iter().find(|(p, _)| p == path).map(|(_, v)| v);
    let values = v.map(|v| [&v.text, &v.eol, &v.crlf, &v.ident, &v.encoding]);
    if let Some(active) = v.and_then(|v| conversion(v, crlf_native, &[])) {
        return active;
    }
    for (name, value) in names.into_iter().zip(values.into_iter().flatten()) {
        match value {
            Value::Unspecified | Value::Unset => {}
            Value::Set => return name.to_owned(),
            Value::Text(t) => return format!("{name}={t}"),
        }
    }
    names.join(" or ")
}

/// Refuse a checkout that the ignore files of its ancestors apply to,
/// when one holds a pattern that can reach a file of it. rg and git stop reading `.gitignore` and
/// `info/exclude` at the top of a repository, which `top` is, so those of
/// a repository around it are no rule here; `.ignore` and `.rgignore`
/// are read all the way up.
fn outer_ignores(top: &Path) -> Result<(), String> {
    for dir in top.ancestors().skip(1) {
        for name in [".ignore", ".rgignore"] {
            let path = dir.join(name);
            if crate::served::reaches(&path, top) {
                return Err(format!(
                    "an ignore file above the checkout applies ({})",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// The tracked files that rules the served commit does not carry ignore:
/// the patterns of the checkout's `info/exclude` and of the global
/// excludes file that the index's walk reads.
fn excluded(top: &Path, held: Option<&str>) -> Result<Vec<String>, String> {
    let exclude = match held {
        Some(exclude) => PathBuf::from(exclude),
        None => vcs::git_path(top, "info/exclude")?,
    };
    let global = global_excludes();
    // The last file passed wins; `info/exclude` wins in the walk.
    let from: Vec<String> = (global.into_iter())
        .chain([top.join(exclude)])
        .filter(|p| crate::served::has_pattern(p))
        .map(|p| format!("--exclude-from={}", p.display()))
        .collect();
    if from.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["ls-files", "-z", "-c", "-i"];
    args.extend(from.iter().map(String::as_str));
    let out = vcs::git(top, &args)?;
    vcs::records(&out)
        .map(|r| {
            std::str::from_utf8(r)
                .map(str::to_owned)
                .map_err(|_| "a changed path is not UTF-8".to_owned())
        })
        .collect()
}

/// The files of the checkout at `top` that the skip list `skip` holds and
/// that a local index of the checkout would hold: what the walk lists
/// (ignore rules, hidden names and symlinks apply), as text. Ascending,
/// with their count and their bytes less leading UTF-8 BOMs. Else, as
/// soon as it lists more than [`MAX_SKIP`] files and before it reads any,
/// why: the reason of the warning.
pub fn resolve(
    top: &Path,
    skip: &[String],
    commit: &str,
    left_out: &mut Vec<Diagnostic>,
) -> Result<Local, String> {
    let mut rules = crate::walk::rules(top);
    let mut listed = Vec::new();
    // The walk of `/` lists every file that another entry would: it goes
    // alone, so that no file counts twice against the limit.
    let root = ["/".to_owned()];
    let entries = match skip.contains(&root[0]) {
        true => &root[..],
        false => skip,
    };
    // The directories walked; an entry below any of them is in its walk.
    // The entries below a directory need not follow it: `a-b/` sorts
    // between `a` and `a/x.c`.
    let mut walked: Vec<&str> = Vec::new();
    for entry in entries {
        // `d/` is a subtree, and the server leaves out all of it; a path
        // without the slash is that path alone, though it is a directory.
        let (rel, tree) = match entry.strip_suffix('/') {
            Some(rel) => (rel, true),
            None => (entry.as_str(), false),
        };
        let below = |d: &&str| {
            d.is_empty()
                || rel
                    .strip_prefix(*d)
                    .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        };
        if walked.iter().any(below) {
            continue;
        }
        let room = MAX_SKIP - listed.len();
        let found = match try_lstat(top, rel) {
            Ok(found) => found,
            // A path of the skip list that cannot be looked at: in neither part.
            Err(e) => {
                left_out.push(Diagnostic::Skipped {
                    path: top.join(rel),
                    why: format!("cannot stat ({e})"),
                });
                continue;
            }
        };
        match found {
            Some(m) if m.is_dir() && tree => {
                walked.push(rel);
                let found = crate::walk::walk_paths_within(top, &top.join(rel), room);
                let found = found.ok_or_else(|| too_many(skip, &walked, commit))?;
                let unlisted = found.unlisted;
                left_out.extend(
                    unlisted
                        .into_iter()
                        .map(|(dir, why)| Diagnostic::Unlisted { dir, why }),
                );
                listed.extend(found.files);
            }
            Some(m) if m.is_file() && !tree && !rules.matched(rel, false).is_ignore() => {
                if room == 0 {
                    return Err(too_many(skip, &walked, commit));
                }
                listed.push(rel.to_owned());
            }
            _ => {}
        }
    }
    listed.sort_unstable();
    listed.dedup();
    let mut local = Local::default();
    for rel in listed {
        // A file that is gone or binary is no news, as at the index; one
        // that cannot be read, or is too large, is left out and named.
        let path = top.join(&rel);
        let text = match crate::binary::read_text(&path) {
            Ok(text) => text,
            Err(None) => continue,
            Err(Some(why)) => {
                left_out.push(Diagnostic::Skipped { path, why });
                continue;
            }
        };
        let bom = text.bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        let len = text.bytes.len() as u64 - if bom { 3 } else { 0 };
        local.bytes += len;
        local.lens.push(len);
        local.files.push(rel);
    }
    Ok(local)
}

/// Why the files to search, listed from the skip list `skip`, passed
/// [`MAX_SKIP`] once the client had walked the directories `walked`: an
/// ignore file that differs and governs one of them, else the count.
fn too_many(skip: &[String], walked: &[&str], commit: &str) -> String {
    let governs =
        |p: &&String| crate::walk::ignore_file_dir(p).is_some_and(|d| walked.contains(&d));
    match skip.iter().find(governs) {
        Some(file) => format!(
            "the ignore file {file} differs from the served commit and governs more than \
             {MAX_SKIP} files"
        ),
        None => format!(
            "more than {MAX_SKIP} files differ from the served commit {}",
            short(commit)
        ),
    }
}

/// The metadata of `rel` below `top`, of the path itself when it is a
/// symlink; none when it is absent or a directory above it is a symlink
/// or not a directory. A file seen through a symlinked directory is
/// outside the tree that the index's walk lists.
pub fn lstat(top: &Path, rel: &str) -> Option<std::fs::Metadata> {
    try_lstat(top, rel).ok().flatten()
}

/// [`lstat`], with why it could not look at a path that may be there: a
/// directory above it that this process cannot search, say. Absent is
/// `Ok(None)`.
pub fn try_lstat(top: &Path, rel: &str) -> std::io::Result<Option<std::fs::Metadata>> {
    let absent = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(e),
    };
    let mut at = top.to_path_buf();
    let mut parts = rel.split('/').filter(|p| !p.is_empty()).peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        let m = match std::fs::symlink_metadata(&at) {
            Ok(m) => m,
            Err(e) => return absent(e),
        };
        if parts.peek().is_none() {
            return Ok(Some(m));
        }
        if !m.is_dir() {
            return Ok(None);
        }
    }
    std::fs::symlink_metadata(top).map(Some).or_else(absent)
}

/// The files a client searches itself, and the shape of a full scan of
/// them.
#[derive(Default)]
pub struct Local {
    pub files: Vec<String>,
    pub bytes: u64,
    /// Each file's bytes, less a leading UTF-8 BOM.
    pub lens: Vec<u64>,
}
