//! Whether a `--store-docs` index holds one commit's files, byte for byte:
//! the served commit, which a client checkout can be compared with.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::manifest::{Commit, DOCS_SHARD};
use crate::walk::WalkNotes;
use fmgrep_vcs::{Entry, entries, git, records};

/// What `git status` says of a checkout before the index walks it.
pub type Before = Result<String, String>;

/// The commit at HEAD of the checkout whose top is `folder`, when no
/// tracked file differs from it; else why not.
pub fn before(folder: &Path) -> Before {
    let folder = std::fs::canonicalize(folder)
        .map_err(|e| format!("cannot resolve {} ({e})", folder.display()))?;
    let top =
        fmgrep_vcs::top(&folder).map_err(|why| match why.contains("not a git repository") {
            true => format!("{} is in no git checkout", folder.display()),
            false => why,
        })?;
    if top != folder {
        return Err(format!(
            "{} is not the top of its git checkout, {}",
            folder.display(),
            top.display()
        ));
    }
    clean_head(&folder)
}

/// HEAD, when `git status` shows no tracked change.
fn clean_head(folder: &Path) -> Result<String, String> {
    let status = git(
        folder,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=no",
            "--ignore-submodules=none",
        ],
    )?;
    let mut head = None;
    for r in records(&status) {
        let r = String::from_utf8_lossy(r);
        match r.strip_prefix("# branch.oid ") {
            Some("(initial)") => return Err("the checkout has no commit yet".to_owned()),
            Some(oid) => head = Some(oid.to_owned()),
            None if r.starts_with("# ") => {}
            // A rename's second path is its own record; the first stops here.
            None => {
                let path = fmgrep_vcs::status_path(&r).unwrap_or(&r);
                return Err(format!("{path} differs from HEAD"));
            }
        }
    }
    head.ok_or_else(|| "git status gave no HEAD".to_owned())
}

/// The checks of [`after`] that need no walk, for an index that must
/// record its served commit, so that it fails before it reads a file: the
/// checks of [`before`], then git status sees every tracked file, HEAD's
/// tree holds no submodule, and no ignore file outside the checkout changes
/// whether the walk skips a file of HEAD's tree. HEAD, else why not.
pub fn early(folder: &Path) -> Before {
    let head = before(folder)?;
    let folder = std::fs::canonicalize(folder)
        .map_err(|e| format!("cannot resolve {} ({e})", folder.display()))?;
    hides_none(&folder)?;
    let listed = git(&folder, &["ls-tree", "-r", "-z", &head])?;
    for entry in entries(&listed) {
        no_submodule(&entry?)?;
    }
    let mut outside = vec![(exclude_file(&folder)?, false)];
    // Sorted as the walk lists them, so that the file reported is the one
    // that the check after the build would report.
    let mut outer = crate::walk::outer_ignores(&folder);
    outer.sort_by(|a, b| a.0.cmp(&b.0));
    let outer = outer.into_iter().filter(|(rel, _)| is_outside(rel));
    outside.extend(outer.map(|(rel, _)| (folder.join(&rel), rel.starts_with("../"))));
    outside_hides(&folder, &listed, &outside)?;
    Ok(head)
}

/// The served commit of the index just built from `folder` into `output`:
/// HEAD, unchanged since [`before`], when git status sees every tracked
/// file, the regular files of HEAD that HEAD's own rules keep are exactly
/// the indexed files plus the skipped ones, every indexed file in `files`
/// (ascending) is a regular file of HEAD whose text is the stored one, every
/// file of HEAD that the walk left out as binary or too large is one the index
/// would leave out as HEAD has it, no entry is a submodule, every ignore file
/// the walk read is one of HEAD, as HEAD has it, and no ignore file from
/// outside the checkout changes whether the walk skips a file of HEAD's tree.
/// Else why not.
pub fn after(
    before: Before,
    folder: &Path,
    output: &Path,
    files: &[String],
    lens: &[u64],
    walk: &WalkNotes,
) -> Result<Commit, String> {
    let head = before?;
    let folder = std::fs::canonicalize(folder)
        .map_err(|e| format!("cannot resolve {} ({e})", folder.display()))?;
    if clean_head(&folder)? != head {
        return Err("HEAD moved during the build".to_owned());
    }
    hides_none(&folder)?;
    // HEAD's tree, not git's index, which can change after git status.
    let listed = git(&folder, &["ls-tree", "-r", "-z", &head])?;
    // What a walk of a clone of HEAD indexes is fixed by HEAD alone, so the
    // walk here must have indexed those files and no other, whatever
    // changed in this checkout while it ran.
    let (_kept, mut rules) = head_rules(&folder, &listed, walk, output)?;
    let mut oids = Vec::with_capacity(files.len());
    let (mut left_out, mut left_oids) = (Vec::new(), Vec::new());
    let mut want = files.iter().peekable();
    let mut skips = walk.skipped.iter().peekable();
    let mut attrs = Vec::new();
    let mut regular = Vec::new();
    for entry in entries(&listed) {
        let entry = entry?;
        no_submodule(&entry)?;
        if entry.path.rsplit(|&b| b == b'/').next() == Some(b".gitattributes") {
            attrs.push(entry.oid);
        }
        if let Some(file) = want.next_if(|f| f.as_bytes() < entry.path) {
            return Err(format!("{file} is not tracked by git"));
        }
        // A skipped file that git does not track is in no checkout.
        while skips.next_if(|f| f.as_bytes() < entry.path).is_some() {}
        if let Some(file) = skips.next_if(|f| f.as_bytes() == entry.path) {
            left_out.push(file);
            left_oids.push(entry.oid);
            continue;
        }
        let indexed = want.next_if(|f| f.as_bytes() == entry.path);
        if !matches!(entry.mode, "100644" | "100755") {
            match indexed {
                Some(file) => return Err(format!("{file} is not a regular file of HEAD")),
                None => continue,
            }
        }
        if indexed.is_some() {
            oids.push(entry.oid);
        }
        regular.push((entry.path, indexed.is_some()));
    }
    if let Some(file) = want.next() {
        return Err(format!("{file} is not tracked by git"));
    }
    // The rules run beside the reads of the blobs, which wait on git.
    let complete = |(path, indexed): (&[u8], bool)| {
        let ignored = rules.matched(os_path(path), false).is_ignore();
        let shown = || String::from_utf8_lossy(path).into_owned();
        match (indexed, ignored, std::str::from_utf8(path).is_ok()) {
            (true, true, _) => Err(format!(
                "{} is indexed, though HEAD's rules leave it out",
                shown()
            )),
            // The walk cannot read a file whose path is not UTF-8.
            (false, false, false) => Err(format!("{} of HEAD is not UTF-8", shown())),
            (false, false, true) => Err(format!("{} of HEAD is missing from the index", shown())),
            _ => Ok(()),
        }
    };
    let (complete, same) = std::thread::scope(|s| {
        let complete = s.spawn(|| regular.into_iter().try_for_each(complete));
        let same = (|| {
            // Whether an attributes file of HEAD can say `eol=crlf`.
            let mut crlf = false;
            fmgrep_vcs::blobs(&folder, &attrs, |_, blob| {
                crlf |= blob.windows(8).any(|w| w == b"eol=crlf");
                Ok(())
            })?;
            same_text(&folder, output, &oids, files, lens, &head, crlf)?;
            left_out_too(&folder, &left_oids, &left_out)
        })();
        let complete = complete
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e));
        (complete, same)
    });
    complete?;
    same?;
    Ok(Commit {
        vcs: "git".to_owned(),
        id: head,
    })
}

/// Whether git status sees every tracked file: no index entry is
/// skip-worktree (as a sparse checkout marks the files it leaves out) or
/// assume-unchanged, as `git ls-files -v` tags them (`S`, lowercase).
/// Such a file can be missing from the tree, and so from the index, while
/// git status shows no change.
fn hides_none(folder: &Path) -> Result<(), String> {
    let repo = fmgrep_vcs::Repo::discover(folder).ok_or_else(|| fmgrep_vcs::no_repo(folder))?;
    let mut hidden = 0;
    repo.tracked(|entry| {
        hidden += usize::from(entry.hidden());
        Ok(())
    })?;
    match hidden {
        0 => Ok(()),
        n => Err(format!(
            "git hides changes to {n} file{} (assume-unchanged or skip-worktree)",
            crate::verbose::plural(n)
        )),
    }
}

/// A path of HEAD's tree as the rules see it: its bytes where paths are bytes.
fn os_path(path: &[u8]) -> &Path {
    #[cfg(unix)]
    return Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
    #[cfg(not(unix))]
    return Path::new(std::str::from_utf8(path).unwrap_or_default());
}

/// A path of HEAD's tree as the walk names it; the walk cannot read a file
/// whose path is not UTF-8.
fn utf8(path: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(path)
        .map_err(|_| format!("{} of HEAD is not UTF-8", String::from_utf8_lossy(path)))
}

/// The walk's rules in a clone of HEAD, once every ignore input of this
/// walk is one that such a clone has too: each ignore file the walk read
/// below the top is a file of HEAD (`listed` is `git ls-tree -r -z HEAD`)
/// with its blob's bytes, unchanged since the walk read it, and those
/// outside the tree (the ancestors', the global excludes file and the
/// checkout's `info/exclude`, wherever git keeps it) change no tracked
/// file's verdict, see [`outside_hides`]. The rules are HEAD's own ignore
/// files, their blobs written at their paths in a new folder that holds
/// nothing else, read with no rule from outside it; they hold while the
/// folder lives, made in `scratch` (the index's own folder, on the
/// checkout's volume when the index is there, and writable whatever
/// `TMPDIR` is).
///
/// What HEAD holds that such a folder cannot (a symlink or a name that is not
/// UTF-8 as an ignore file, a `.jj` symlink, an ignore file that a filter
/// changes on checkout) refuses only where the walk enters the folder that
/// holds it: a walk never reads an ignore file in a folder it does not enter.
fn head_rules(
    folder: &Path,
    listed: &[u8],
    walk: &WalkNotes,
    scratch: &Path,
) -> Result<(tempfile::TempDir, ignore::IncrementalIgnore), String> {
    let mut head = std::collections::BTreeMap::new();
    // A folder that holds a `.jj` counts as the top of a repository to the
    // walk, whatever HEAD holds below it.
    let mut jj = std::collections::BTreeSet::new();
    // What HEAD holds that the scratch folder cannot, by path.
    let mut odd: Vec<(&[u8], String)> = Vec::new();
    for entry in entries(listed) {
        let entry = entry?;
        let mut end = 0;
        for part in entry.path.split(|&b| b == b'/') {
            end += part.len();
            if part == b".jj" {
                if end == entry.path.len() && entry.mode == "120000" {
                    odd.push((
                        entry.path,
                        format!(
                            "the repository marker {} is a symlink in HEAD",
                            String::from_utf8_lossy(entry.path)
                        ),
                    ));
                }
                jj.insert(&entry.path[..end]);
            }
            end += 1;
        }
        let name = entry.path.rsplit(|&b| b == b'/').next().unwrap_or_default();
        if !crate::walk::IGNORE_FILES
            .iter()
            .any(|n| n.as_bytes() == name)
        {
            continue;
        }
        let path = match utf8(entry.path) {
            Ok(path) => path,
            Err(why) => {
                odd.push((entry.path, why));
                continue;
            }
        };
        // A clone reads the file a link points to, which HEAD may not hold.
        if entry.mode == "120000" {
            odd.push((
                entry.path,
                format!("the ignore file {path} is a symlink in HEAD"),
            ));
            head.insert(path, (entry.oid, None, true));
            continue;
        }
        head.insert(path, (entry.oid, None, false));
    }
    let mut outside = vec![(exclude_file(folder)?, false)];
    for (rel, stamp) in &walk.ignores {
        match (!is_outside(rel), stamp) {
            (true, Some(stamp)) => match head.get_mut(rel.as_str()) {
                // The walk read a link: it is in a folder the walk entered.
                Some((_, _, true)) => {
                    return Err(format!("the ignore file {rel} is a symlink in HEAD"));
                }
                Some((_, read, _)) => *read = Some(*stamp),
                None => return Err(format!("the ignore file {rel} is not tracked by git")),
            },
            (true, None) => {}
            (false, _) => outside.push((folder.join(rel), rel.starts_with("../"))),
        }
    }
    outside_hides(folder, listed, &outside)?;
    let failed = |e: std::io::Error| format!("cannot write HEAD's ignore files ({e})");
    let tmp = tempfile::Builder::new()
        .prefix(".head-rules")
        .tempdir_in(scratch)
        .map_err(failed)?;
    std::fs::create_dir(tmp.path().join(".git")).map_err(failed)?;
    for path in jj {
        std::fs::create_dir_all(tmp.path().join(os_path(path))).map_err(failed)?;
    }
    let rows: Vec<_> = head.into_iter().filter(|(_, (_, _, link))| !link).collect();
    let oids: Vec<_> = rows.iter().map(|(_, (oid, _, _))| *oid).collect();
    let mut differ = Vec::new();
    fmgrep_vcs::blobs(folder, &oids, |i, blob| {
        let (rel, (_, read, _)) = rows[i];
        // A filter can change an ignore file on checkout while git status
        // shows no change, whether or not the walk read it.
        let path = folder.join(rel);
        let now = std::fs::read(&path).ok();
        if read.is_some_and(|stamp| crate::walk::stamp(&path) != Some(stamp)) {
            return Err(format!("the ignore file {rel} changed during the build"));
        }
        if now.as_ref() != Some(&blob) {
            let why = format!("the ignore file {rel} differs from its blob in HEAD");
            // One the walk read is in a folder it entered.
            if read.is_some() {
                return Err(why);
            }
            differ.push((rel.as_bytes(), why));
        }
        let failed = |e: std::io::Error| {
            format!(
                "cannot write HEAD's ignore file {rel} into {} ({e})",
                tmp.path().display()
            )
        };
        let path = tmp.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap_or(tmp.path())).map_err(failed)?;
        // Not over another: two paths that differ only in case are one here.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(failed)?;
        std::io::Write::write_all(&mut file, &blob).map_err(failed)
    })?;
    let mut rules = crate::walk::own_rules(tmp.path());
    // A folder the walk enters: neither it nor a folder above it is ignored
    // or hidden.
    for (path, why) in odd.into_iter().chain(differ) {
        let mut entered = true;
        let mut end = 0;
        for part in path.split(|&b| b == b'/') {
            end += part.len();
            if end == path.len() {
                break;
            }
            if rules.matched(os_path(&path[..end]), true).is_ignore() {
                entered = false;
                break;
            }
            end += 1;
        }
        if entered {
            return Err(why);
        }
    }
    Ok((tmp, rules))
}

/// `.git/info/exclude`, as the walk lists it.
const GIT_EXCLUDE: &str = ".git/info/exclude";

/// Whether the walk's ignore file `rel` is outside the tree: an
/// ancestor's, the global excludes file or `info/exclude`.
fn is_outside(rel: &str) -> bool {
    rel.starts_with('/') || rel.starts_with("../") || rel.ends_with(GIT_EXCLUDE)
}

/// The checkout's `info/exclude`, wherever git keeps it: a linked
/// worktree shares its repository's.
fn exclude_file(folder: &Path) -> Result<PathBuf, String> {
    fmgrep_vcs::git_path(folder, "info/exclude")
}

/// Why the index records no commit, if an ignore file of `outside` (flag:
/// above the checkout) changes whether the walk skips a file of HEAD's
/// tree (`listed` is `git ls-tree -r -z HEAD`). A file that holds no
/// pattern, or one that [`reaches`] nothing, is passed over; else the
/// walk's rules are compared, for each file of the tree, with the rules of
/// the checkout alone, in this process.
fn outside_hides(folder: &Path, listed: &[u8], outside: &[(PathBuf, bool)]) -> Result<(), String> {
    let mut candidates: Vec<_> = outside
        .iter()
        .filter(|(p, above)| match above {
            true => reaches(p, folder),
            false => has_pattern(p),
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    // In rg's order: an ancestor's file (the nearest directory first, and
    // `.rgignore` before `.ignore`), then `info/exclude`, then the global
    // file; the first that decides is the one to name.
    candidates.sort_by_key(|(p, above)| {
        let ups = p
            .components()
            .filter(|c| matches!(c, std::path::Component::ParentDir));
        match (above, p.ends_with("info/exclude")) {
            (true, _) => (0, ups.count(), !p.ends_with(".rgignore")),
            (_, true) => (1, 0, false),
            _ => (2, 0, false),
        }
    });
    let (mut full, mut own) = (crate::walk::rules(folder), crate::walk::own_rules(folder));
    for entry in entries(listed) {
        let entry = entry?;
        // A symlink is never indexed, whatever its name.
        if entry.mode == "120000" {
            continue;
        }
        // The walk may hide such a path and no rule here can tell.
        let Ok(path) = std::str::from_utf8(entry.path) else {
            return Err(format!(
                "{} of HEAD is not UTF-8",
                String::from_utf8_lossy(entry.path)
            ));
        };
        let (now, alone) = (
            full.matched(path, false).is_ignore(),
            own.matched(path, false).is_ignore(),
        );
        if now == alone {
            continue;
        }
        let verb = if now { "hides" } else { "re-includes" };
        let file = candidates.into_iter().find_map(|(p, above)| {
            let root = match above {
                true => p.parent().and_then(|d| std::fs::canonicalize(d).ok())?,
                false => folder.to_path_buf(),
            };
            let mut builder = ignore::gitignore::GitignoreBuilder::new(&root);
            builder.add(p);
            let matcher = builder.build().ok()?;
            // The file and the directories above it below the checkout: the
            // walk tests nothing above that.
            let dirs = path.match_indices('/').map(|(i, _)| (&path[..i], true));
            let hit = dirs.chain([(path, false)]).any(|(rel, dir)| {
                let found = matcher.matched(folder.join(rel), dir);
                if now {
                    found.is_ignore()
                } else {
                    found.is_whitelist()
                }
            });
            hit.then(|| format!("the ignore file {}", p.display()))
        });
        let file = file.unwrap_or_else(|| "an ignore file".to_owned());
        return Err(format!("{file} outside the checkout {verb} {path}"));
    }
    Ok(())
}

/// Why the index records no commit, if `entry` of HEAD's tree is a
/// submodule.
fn no_submodule(entry: &Entry<'_>) -> Result<(), String> {
    match entry.mode {
        "160000" => Err(format!(
            "the checkout holds a submodule ({})",
            String::from_utf8_lossy(entry.path)
        )),
        _ => Ok(()),
    }
}

/// The patterns of an ignore file's `text`: the lines that are neither
/// blank nor a comment. Leading blanks belong to a pattern: ` #a` is one.
fn patterns(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|&b| b == b'\n')
        .map(<[u8]>::trim_ascii_end)
        .filter(|l| !l.is_empty() && !l.starts_with(b"#"))
}

/// Whether the ignore file at `path` exists and holds a pattern.
pub fn has_pattern(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|text| patterns(&text).next().is_some())
}

/// Whether the attributes file at `path` exists and assigns an attribute
/// that can convert a file (`text`, `eol`, `crlf`, `ident`, `filter`,
/// `working-tree-encoding` or `binary`), or defines a macro, or uses one
/// that a top-level attributes file of `tops` (read only when needed)
/// defines: a macro can stand for them. One that sets `diff` or
/// `linguist-vendored` converts nothing.
pub fn converts(path: &Path, tops: impl FnOnce() -> Vec<Vec<u8>>) -> bool {
    const CONVERTING: [&str; 7] = [
        "text",
        "eol",
        "crlf",
        "ident",
        "filter",
        "working-tree-encoding",
        "binary",
    ];
    let Ok(text) = std::fs::read(path) else {
        return false;
    };
    // Git skips blanks before a comment or `[attr]`.
    let lines: Vec<_> = patterns(&text)
        .map(<[u8]>::trim_ascii_start)
        .filter(|l| !l.starts_with(b"#"))
        .map(String::from_utf8_lossy)
        .collect();
    let names: Vec<&str> = (lines.iter())
        .flat_map(|l| l.split_ascii_whitespace().skip(1))
        .map(|a| a.trim_start_matches(['-', '!']))
        .map(|a| a.split('=').next().unwrap_or(a))
        .collect();
    lines.iter().any(|l| l.starts_with("[attr]"))
        || names.iter().any(|n| CONVERTING.contains(n))
        || !names.is_empty() && {
            let tops = tops();
            let macros: Vec<&[u8]> = (tops.iter().flat_map(|t| patterns(t)))
                .filter_map(|l| l.trim_ascii_start().strip_prefix(b"[attr]"))
                .filter_map(|l| l.split(|b| b.is_ascii_whitespace()).next())
                .collect();
            names.iter().any(|n| macros.contains(&n.as_bytes()))
        }
}

/// Whether the `.ignore` or `.rgignore` file at `path`, in a directory
/// above `root`, holds a pattern that can change what a walk of `root`
/// lists. rg tests neither the root nor what lies above it, so a pattern
/// that names one path (anchored, no glob character: `/clone/`,
/// `!/clone/`) matches no entry of the walk unless that path is below the
/// root.
pub fn reaches(path: &Path, root: &Path) -> bool {
    let Ok(text) = std::fs::read(path) else {
        return false;
    };
    let dir = path.parent().and_then(|d| std::fs::canonicalize(d).ok());
    let root = std::fs::canonicalize(root).ok();
    patterns(&text).any(|p| match (&dir, &root) {
        (Some(dir), Some(root)) => names_below(p, dir, root),
        _ => true,
    })
}

/// Whether the pattern `p`, of an ignore file in `dir`, may match an
/// entry below `root`: unless it is anchored, without glob characters (`*?[`,
/// `{` for an alternation, and the escape `\`), and names `root` or a path
/// that is not below it.
fn names_below(p: &[u8], dir: &Path, root: &Path) -> bool {
    let Ok(p) = std::str::from_utf8(p) else {
        return true;
    };
    let p = p.strip_prefix('!').unwrap_or(p);
    let p = p.strip_suffix('/').unwrap_or(p);
    let anchored = p.strip_prefix('/').or(p.contains('/').then_some(p));
    match anchored {
        Some(rel)
            if !rel.contains(['*', '?', '[', '{', '\\'])
                && rel.split('/').all(|c| !matches!(c, "" | "." | "..")) =>
        {
            let joined = dir.join(rel);
            joined != root && joined.starts_with(root)
        }
        _ => true,
    }
}

/// Whether each stored document is the text of its blob, as the index
/// reads a file (or its `eol=crlf` checkout form when fixed by HEAD's
/// attributes), and, when `crlf` (an attributes file of HEAD may say
/// `eol=crlf`), whether a document stored with a bare LF is one that
/// HEAD's attributes leave alone: one `git cat-file --batch`,
/// `docs.shard` read in order.
fn same_text(
    folder: &Path,
    output: &Path,
    oids: &[&str],
    files: &[String],
    lens: &[u64],
    oid: &str,
    crlf: bool,
) -> Result<(), String> {
    let path = output.join(DOCS_SHARD);
    let failed = |e: std::io::Error| format!("cannot read {} ({e})", path.display());
    let mut shard =
        std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&path).map_err(failed)?);
    let mut stored = Vec::new();
    // Documents that equal the `eol=crlf` form of their blob (kept_lf
    // false) or the blob with a bare LF (kept_lf true), and whether
    // `text=auto` would convert it: what the attributes must allow, or
    // must not.
    let mut checks: Vec<(usize, bool, bool)> = Vec::new();
    fmgrep_vcs::blobs(folder, oids, |i, blob| {
        stored.resize(lens[i] as usize, 0);
        shard.read_exact(&mut stored).map_err(failed)?;
        // A document with CRs may be the blob under `eol=crlf`.
        let form = stored.contains(&b'\r').then(|| crlf_form(&blob));
        let bare = |form: &Option<Option<Vec<u8>>>| match form {
            Some(f) => f.is_some(),
            None => blob.contains(&b'\n'),
        };
        let auto = (form.as_ref().is_some_and(|f| f.is_some()) || crlf && bare(&form))
            && auto_converts(&blob);
        let kept = crlf && bare(&form);
        match crate::binary::text(blob) {
            Ok(text) if text.bytes == stored => {
                if kept {
                    checks.push((i, auto, true));
                }
                Ok(())
            }
            _ => match form.flatten().map(crate::binary::text) {
                Some(Ok(text)) if text.bytes == stored => {
                    checks.push((i, auto, false));
                    Ok(())
                }
                _ => Err(format!("{} differs from its blob in HEAD", files[i])),
            },
        }
    })?;
    fixed(folder, oid, files, &checks)
}

/// Whether the commit alone fixes the conversion of each checked document:
/// one that equals the `eol=crlf` form of its blob must be converted by
/// the attributes, one that holds a bare LF (`kept_lf`) must not be. One
/// `git check-attr` on the attributes of the commit's tree, with no global
/// or system file. `info/attributes` outranks the tree's files and no
/// clone has it, so it must assign no attribute that converts (see
/// [`converts`]; a macro of HEAD's top `.gitattributes` counts). Where that
/// cannot be asked (one there, or a git older than 2.40), the first
/// converted file differs, and a file kept with LF gets a reason that says so.
fn fixed(
    folder: &Path,
    oid: &str,
    files: &[String],
    checks: &[(usize, bool, bool)],
) -> Result<(), String> {
    if checks.is_empty() {
        return Ok(());
    }
    let differs = |i: usize| Err(format!("{} differs from its blob in HEAD", files[i]));
    // Where the attributes cannot be asked: a converted file differs from
    // its blob; else no honest claim about a clone is possible.
    let unknown = |why: &str| match checks.iter().find(|c| !c.2) {
        Some(&(i, _, _)) => differs(i),
        None => Err(format!(
            "cannot tell whether a clone writes CRLF where HEAD's attributes \
             say eol=crlf ({why})"
        )),
    };
    let top = || {
        let blob = format!("{oid}:.gitattributes");
        Vec::from_iter(fmgrep_vcs::git(folder, &["cat-file", "blob", &blob]).ok())
    };
    if converts(&exclude_file(folder)?.with_file_name("attributes"), top) {
        return unknown("info/attributes may convert files");
    }
    let paths: Vec<u8> = (checks.iter())
        .flat_map(|&(i, _, _)| [files[i].as_bytes(), b"\0"])
        .flatten()
        .copied()
        .collect();
    let args = [
        "-c",
        "core.attributesFile=/dev/null",
        "check-attr",
        "--source",
        oid,
        "-z",
        "--stdin",
        "text",
        "eol",
        "crlf",
        "filter",
        "ident",
        "working-tree-encoding",
    ];
    let env = [("GIT_ATTR_NOSYSTEM", "1")];
    // A git older than 2.40 has no `--source`; git says why it failed.
    let out = match fmgrep_vcs::git_with_input(folder, &args, &env, &paths) {
        Ok(out) => out,
        Err(e) => {
            return unknown(&format!(
                "`git check-attr --source` (git 2.40) failed ({e})"
            ));
        }
    };
    // `<path>`, `<attribute>`, `<value>`, for each attribute, in order;
    // an empty value (`filter=`) is a field too.
    let fields: Vec<&[u8]> = out
        .strip_suffix(b"\0")
        .unwrap_or(&out)
        .split(|&b| b == 0)
        .collect();
    let (groups, rest) = fields.as_chunks::<18>();
    if groups.len() != checks.len() || !rest.is_empty() {
        return unknown("`git check-attr` gave an incomplete answer");
    }
    for (&(i, auto, kept_lf), got) in checks.iter().zip(groups) {
        let value = |n: usize| got[3 * n + 2];
        if kept_lf {
            // Git reads a `text` value it knows, else the legacy `crlf`:
            // `eol=crlf` writes CRLF unless that is unset (binary), or
            // `auto` finds no text.
            let action = match value(0) {
                v @ (b"set" | b"input" | b"unset" | b"auto") => v,
                _ => value(2),
            };
            if value(1) == b"crlf" && action != b"unset" && (action != b"auto" || auto) {
                return Err(format!(
                    "{} holds LF where a clone of HEAD holds CRLF (eol=crlf)",
                    files[i]
                ));
            }
            continue;
        }
        let text =
            matches!(value(0), b"set" | b"input" | b"unspecified") || (value(0) == b"auto" && auto);
        let others = (2..6).all(|n| value(n) == b"unspecified");
        if !(text && value(1) == b"crlf" && others) {
            return differs(i);
        }
    }
    Ok(())
}

/// The checkout form of `blob` under `eol=crlf`: each LF that no CR
/// precedes becomes CRLF, whatever else the blob holds. None when there is
/// no such LF.
fn crlf_form(blob: &[u8]) -> Option<Vec<u8>> {
    let mut form = Vec::with_capacity(blob.len() + blob.len() / 16);
    let mut before = 0u8;
    for &b in blob {
        if b == b'\n' && before != b'\r' {
            form.push(b'\r');
        }
        form.push(b);
        before = b;
    }
    (form.len() != blob.len()).then_some(form)
}

/// Whether `text=auto eol=crlf` converts `blob`, as git decides: no CR and
/// no NUL, and not mostly unprintable (git's `convert_is_binary`).
fn auto_converts(blob: &[u8]) -> bool {
    let (mut printable, mut other) = (0usize, 0usize);
    for &c in blob {
        match c {
            b'\r' | 0 => return false,
            b'\n' => {}
            127 => other += 1,
            8 | 9 | 12 | 27 => printable += 1,
            0..=31 => other += 1,
            _ => printable += 1,
        }
    }
    // A final ^Z does not count.
    if blob.last() == Some(&26) {
        other -= 1;
    }
    (printable >> 7) >= other
}

/// Whether the index would leave out each blob of `oids` too, as it left
/// out the file of `files`: a filter can make a text blob binary on
/// checkout, while git status shows no change.
fn left_out_too(folder: &Path, oids: &[&str], files: &[&String]) -> Result<(), String> {
    fmgrep_vcs::blobs(folder, oids, |i, blob| match crate::binary::text(blob) {
        Err(_) => Ok(()),
        Ok(_) => Err(format!("{} differs from its blob in HEAD", files[i])),
    })
}

/// [`after`], said on stderr in one note.
pub fn note(commit: &Result<Commit, String>) {
    match commit {
        Ok(c) => crate::eprintln_whole!("note: the index holds commit {}", c.id),
        Err(why) => crate::eprintln_whole!("note: the index records no served commit ({why})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `eol=crlf` turns each LF that no CR precedes into CRLF, and leaves
    /// a lone CR, a NUL and a last line with no LF as they are.
    #[test]
    fn crlf_form_adds_a_cr_before_each_bare_lf() {
        let form = |b: &[u8]| crlf_form(b).map(|f| f.escape_ascii().to_string());
        assert_eq!(form(b"a\nb\n").as_deref(), Some("a\\r\\nb\\r\\n"));
        assert_eq!(form(b"a\r\nb\n").as_deref(), Some("a\\r\\nb\\r\\n"));
        assert_eq!(form(b"a\rb\n").as_deref(), Some("a\\rb\\r\\n"));
        assert_eq!(form(b"a\r\nb\r\n"), None);
        assert_eq!(form(b"no newline"), None);
    }

    /// `text=auto` leaves alone a blob with a CR or a NUL, or mostly
    /// unprintable.
    #[test]
    fn auto_converts_text_without_cr_or_nul() {
        assert!(auto_converts(b"a\nb\n\ttab\n"));
        assert!(!auto_converts(b"a\r\nb\n"));
        assert!(!auto_converts(b"a\0b\n"));
        assert!(!auto_converts(&[1, 2, 3, b'\n']));
    }

    /// A tracked path that is not UTF-8 cannot be checked against the
    /// rules, so an outside ignore file with a pattern refuses the commit.
    #[test]
    fn a_path_that_is_not_utf8_refuses_when_an_outside_file_has_a_pattern() {
        let dir = std::env::temp_dir().join(format!("fmgrep-served-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ignore = dir.join("ignore");
        std::fs::write(&ignore, "*.bin\n").unwrap();
        let listed = b"100644 blob 0123456789abcdef0123456789abcdef01234567\t\xff.bin\0";
        let why = outside_hides(&dir, listed, &[(ignore, false)]).unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(why, "\u{fffd}.bin of HEAD is not UTF-8");
    }

    /// A symlink is never indexed: its name, UTF-8 or not, is no reason.
    #[test]
    fn a_symlink_that_is_not_utf8_is_passed_over() {
        let dir = std::env::temp_dir().join(format!("fmgrep-served-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ignore = dir.join("ignore");
        std::fs::write(&ignore, "*.bin\n").unwrap();
        let listed = b"120000 blob 0123456789abcdef0123456789abcdef01234567\t\xff.bin\0";
        let got = outside_hides(&dir, listed, &[(ignore, false)]);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got, Ok(()));
    }
}
