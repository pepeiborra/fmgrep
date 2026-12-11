//! Indexable-document discovery: the one enumeration shared by `index` and
//! the bench harness.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::binary::{MAX_DOC_BYTES, Skip, Text, text, whole_text};
use crate::pool;
use crate::verbose::verbose;

/// Documents one read batch holds: bounded by count AND by bytes, so a batch
/// of huge files cannot raise the walk's peak.
const READ_BATCH_DOCS: usize = 64;
const READ_BATCH_BYTES: u64 = 32 << 20;

/// An indexable document and its bytes.
#[derive(Debug, Clone)]
pub struct Document {
    /// Positional id: the document's index in the enumeration.
    pub id: usize,
    /// `/`-separated path relative to the corpus root, lossy-decoded.
    pub path: String,
    pub bytes: Vec<u8>,
}

/// A file's `(size, mtime)` as the walk read it: what a files-source index
/// checks the indexed file against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub len: u64,
    /// Nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
}

impl Stamp {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            mtime_ns: mtime_ns(meta),
        }
    }
}

#[cfg(unix)]
fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

#[cfg(not(unix))]
fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    let at = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
    match at.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    }
}

/// Bytes-free descriptor of one indexable document; its id is its position
/// in [`discover_index_meta`]'s list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocMeta {
    /// `/`-separated path relative to the corpus root, lossy-decoded. The
    /// enumeration reopens documents through it, so a non-UTF-8 file name is
    /// not addressable.
    pub path: String,
    pub len: u64,
}

/// What the walk saw besides documents; every list ascending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkNotes {
    /// Every listed directory, root-relative, `""` the root, stamped before
    /// listing; `None` when unstattable.
    pub dirs: Vec<(String, Option<Stamp>)>,
    /// Every ignore file below the root, root-relative, stamped before it is
    /// read; then, `None` when absent, those of the root and its ancestors
    /// (`../`-prefixed) and the global excludes file (absolute).
    pub ignores: Vec<(String, Option<Stamp>)>,
    /// Every file the index walk listed and left out, binary or too large,
    /// root-relative.
    pub skipped: Vec<String>,
}

/// The ignore files a directory may hold, besides [`GIT_EXCLUDE`].
pub use fmgrep_watchman::prune::IGNORE_FILES;
const GIT_EXCLUDE: &str = ".git/info/exclude";

/// rg's default walk: ignore files honoured, hidden names and symlinks skipped.
fn builder(root: &Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder.add_custom_ignore_filename(".rgignore");
    builder
}

/// The walk's rule for one root-relative path at a time.
pub fn rules(root: &Path) -> ignore::IncrementalIgnore {
    builder(root).build_matchers().remove(0)
}

/// The walk's rules without any ignore file from outside the checkout: no
/// ancestor's, no global excludes file, no `info/exclude`.
pub fn own_rules(root: &Path) -> ignore::IncrementalIgnore {
    let mut builder = builder(root);
    builder.parents(false).git_global(false).git_exclude(false);
    builder.build_matchers().remove(0)
}

/// Watchman glob terms for the ignore rules of the checkout at `top`, or
/// `None` when pruning is off; see [`fmgrep_watchman::prune::collect`]. Of the
/// root-relative ignore files `names`, only those in a directory that
/// ripgrep's walk enters are read: the rules decide, so an ignore file inside
/// an ignored directory (`out/.gitignore` under `out/`) is not. Every other
/// file is read, and one that cannot be read leaves no terms.
pub fn prune_terms(
    top: &Path,
    names: &[String],
    exclude: Option<&str>,
    global_excludes: Option<&Path>,
) -> Option<Vec<String>> {
    let kept = reachable_ignore_files(top, names, global_excludes);
    fmgrep_watchman::prune::collect(top, &kept, exclude, global_excludes)
}

/// The ignore files among `names` that the walk of `top` may read. The
/// walk is rg's, but for the ignore files above `top` (the client refuses
/// them before it gets here) and the global excludes file, which is `global_excludes`
/// and nothing else; a hidden directory that no rule ignores is entered.
fn reachable_ignore_files(
    top: &Path,
    names: &[String],
    global_excludes: Option<&Path>,
) -> Vec<String> {
    let mut builder = builder(top);
    builder
        .current_dir(top)
        .hidden(false)
        .parents(false)
        .git_global(false);
    if let Some(global) = global_excludes {
        // A missing file adds no rule; collect fails closed on any other error.
        let _ = builder.add_ignore(global);
    }
    let mut rules = builder.build_matchers().remove(0);
    let mut kept = Vec::new();
    for name in names {
        let (dir, base) = name.rsplit_once('/').unwrap_or(("", name));
        let listed = fmgrep_watchman::prune::ignore_file_basename(base).is_some()
            && !name.starts_with(".git/")
            && !name.contains("/.git/");
        if listed && (dir.is_empty() || !rules.matched(dir, true).is_ignore()) {
            kept.push(name.clone());
        }
    }
    kept
}

/// The directory whose rules ignore file `rel` changes, if it is one.
pub fn ignore_file_dir(rel: &str) -> Option<&str> {
    if let Some(dir) = rel.strip_suffix(GIT_EXCLUDE) {
        return (dir.is_empty() || dir.ends_with('/')).then(|| dir.trim_end_matches('/'));
    }
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    fmgrep_watchman::prune::ignore_file_basename(name).map(|_| dir)
}

/// A tree's root, open to stamp the names under it. On Unix each stamp is
/// one `fstatat` against the root's descriptor, which resolves only the
/// name, not every directory of the root's path again; elsewhere, a `stat`
/// of the joined path.
pub struct Root {
    path: PathBuf,
    #[cfg(unix)]
    dir: Option<rustix::fd::OwnedFd>,
}

impl Root {
    pub fn open(path: &Path) -> Self {
        #[cfg(unix)]
        use rustix::fs::{Mode, OFlags, open};

        Self {
            path: path.to_owned(),
            #[cfg(unix)]
            dir: open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stamp of directory `rel` (`""` the root, symlinks followed); a
    /// symlink below the root is not followed. `None` unless it is a directory.
    pub fn dir(&self, rel: &str) -> Option<Stamp> {
        let stat = if rel.is_empty() {
            self.stat(".", true)
        } else {
            self.stat(rel, false)
        };
        stat.filter(|&(dir, _)| dir).map(|(_, s)| s)
    }

    /// The stamp of the file `rel` below the root, symlinks followed; `None`
    /// when absent.
    pub fn file(&self, rel: &str) -> Option<Stamp> {
        self.stat(rel, true).map(|(_, s)| s)
    }

    /// Whether `rel` is a directory, and its stamp.
    #[cfg(unix)]
    fn stat(&self, rel: &str, follow: bool) -> Option<(bool, Stamp)> {
        use rustix::fs::{AtFlags, FileType, statat};
        let Some(dir) = &self.dir else {
            return stat_path(&self.path.join(rel), follow);
        };
        let flags = if follow {
            AtFlags::empty()
        } else {
            AtFlags::SYMLINK_NOFOLLOW
        };
        let st = statat(dir, rel, flags).ok()?;
        // The field types differ by platform: i64 here, narrower elsewhere.
        #[allow(clippy::useless_conversion)]
        let stamp = Stamp {
            len: u64::try_from(st.st_size).unwrap_or(0),
            mtime_ns: i64::try_from(st.st_mtime)
                .unwrap_or(0)
                .saturating_mul(1_000_000_000)
                .saturating_add(i64::try_from(st.st_mtime_nsec).unwrap_or(0)),
        };
        Some((
            FileType::from_raw_mode(st.st_mode) == FileType::Directory,
            stamp,
        ))
    }

    #[cfg(not(unix))]
    fn stat(&self, rel: &str, follow: bool) -> Option<(bool, Stamp)> {
        stat_path(&self.path.join(rel), follow)
    }
}

/// Whether `path` is a directory, and its stamp.
fn stat_path(path: &Path, follow: bool) -> Option<(bool, Stamp)> {
    let meta = if follow {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    meta.ok().map(|m| (m.is_dir(), Stamp::of(&m)))
}

/// `path`'s stamp, symlinks followed; `None` when absent.
pub fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path).ok().map(|m| Stamp::of(&m))
}

/// `dir`'s ignore files, each stamped.
pub fn ignore_files(dir: &Path) -> impl Iterator<Item = (&'static str, Option<Stamp>)> + '_ {
    ignore_names().map(|name| (name, stamp(&dir.join(name))))
}

pub(crate) fn ignore_names() -> impl Iterator<Item = &'static str> {
    IGNORE_FILES.into_iter().chain([GIT_EXCLUDE])
}

/// `rel/name`, `name` alone at the root.
pub fn join_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_owned()
    } else {
        format!("{rel}/{name}")
    }
}

/// The ignore inputs from above the root: those of the root and its
/// ancestors, then the global excludes file. rg reads the `.gitignore`
/// and `info/exclude` of the ancestors only up to the top of the
/// repository that holds the root, the nearest directory with a `.git`
/// (file or directory) or a `.jj`; a repository nested in another has
/// the rules of its own. `.ignore` and `.rgignore` go all the way up.
/// Outside any repository the walk lists them all.
pub fn outer_ignores(root: &Path) -> Vec<(String, Option<Stamp>)> {
    let mut rows = Vec::new();
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let top = canonical
        .ancestors()
        .position(|d| d.join(".git").exists() || d.join(".jj").exists());
    for (up, dir) in canonical.ancestors().enumerate() {
        let prefix = "../".repeat(up);
        let vcs = top.is_none_or(|top| up <= top);
        let read = |name: &str| vcs || matches!(name, ".ignore" | ".rgignore");
        rows.extend(
            ignore_files(dir)
                .filter(|(name, _)| read(name))
                .map(|(name, s)| (format!("{prefix}{name}"), s)),
        );
    }
    if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
        rows.push((global.to_string_lossy().into_owned(), stamp(&global)));
    }
    rows
}

/// The definition of "indexable": every file `rg --files` lists under
/// `root`, sorted by relative path, positional ids. A file [`text`] refuses
/// is skipped: a binary one in one [`skip_summary`] line by default, a
/// `warning:` each under [`verbose`]; a too-large one with a `warning:`
/// always. A file gone by the time it is read is left out, with one summary
/// `warning:` (one per file under [`verbose`]). An unlistable directory or an
/// all-skipped tree is `Err`. `f` takes `(rel path, text, stamp, bytes read)`,
/// the stamp being the read handle's fstat before the read; its `Err` stops
/// the walk at once and is returned verbatim.
///
/// `exclude` is a directory that is never descended: an index dir written
/// under `root` is output, not input.
///
/// Documents are read in parallel batches and handed to `f` in path order, so
/// parallelism changes neither the ids nor the order of the skip lines.
pub fn for_each_index_doc(
    root: &Path,
    exclude: Option<&Path>,
    f: impl FnMut(&str, Text, Stamp, u64) -> Result<(), String>,
) -> Result<WalkNotes, String> {
    for_each_listed_doc(root, exclude, |_| {}, f)
}

/// [`for_each_index_doc`], calling `listed` with the number of files the
/// walk listed, the ones it will skip included, once it has listed them
/// all and before it reads the first.
pub fn for_each_listed_doc(
    root: &Path,
    exclude: Option<&Path>,
    listed: impl FnOnce(usize),
    mut f: impl FnMut(&str, Text, Stamp, u64) -> Result<(), String>,
) -> Result<WalkNotes, String> {
    let (rels, mut notes) = list(root, exclude)?;
    if rels.is_empty() {
        return Err(format!(
            "error: no indexable files in {} (every file is ignored, hidden or a symlink)",
            root.display()
        ));
    }
    listed(rels.len());
    let mut kept = 0usize;
    let mut skipped = 0usize;
    let mut vanished = 0usize;
    let mut at = 0usize;
    while at < rels.len() {
        let end = batch_end(&rels, at);
        let batch = &rels[at..end];
        let read = read_batch(root, batch, &|(rel, _): &(String, u64)| rel.as_str())?;
        for ((rel, _), read) in batch.iter().zip(read) {
            // Deleted since it was listed: as if it had been deleted before the run.
            let Some((raw, stamp)) = read else {
                vanished += 1;
                if verbose() {
                    crate::eprintln_whole!("warning: skipping {rel}: vanished while indexing");
                }
                continue;
            };
            let got = raw.len() as u64;
            let text = if stamp.len > MAX_DOC_BYTES {
                Err(Skip::TooLarge)
            } else {
                text(raw)
            };
            let text = match text {
                Ok(text) => text,
                Err(why) => {
                    let binary = why == Skip::Binary;
                    skipped += usize::from(binary);
                    if !binary || verbose() {
                        crate::eprintln_whole!("warning: skipping {rel}: {why}");
                    }
                    notes.skipped.push(rel.clone());
                    continue;
                }
            };
            f(rel, text, stamp, got)?;
            kept += 1;
        }
        at = end;
    }
    if kept == 0 {
        let why = if vanished > 0 {
            "every file vanished while indexing"
        } else {
            "every file skipped as binary or too large"
        };
        return Err(format!(
            "error: no indexable files in {} ({why})",
            root.display()
        ));
    }
    if skipped > 0 {
        crate::eprintln_whole!("{}", skip_summary(skipped));
    }
    if vanished > 0 {
        crate::eprintln_whole!("warning: {vanished} file(s) vanished while indexing; left out");
    }
    Ok(notes)
}

/// Whether `path` is the canonical `exclude`.
fn is_excluded(path: &Path, exclude: Option<&Path>) -> bool {
    exclude.is_some_and(|x| {
        x.file_name() == path.file_name() && std::fs::canonicalize(path).is_ok_and(|p| p == x)
    })
}

fn is_dir(entry: &ignore::DirEntry) -> bool {
    entry.file_type().is_some_and(|t| t.is_dir())
}

/// The walk's files, sorted, each with its length, and what it saw besides.
fn list(root: &Path, exclude: Option<&Path>) -> Result<(Vec<(String, u64)>, WalkNotes), String> {
    let exclude = exclude.and_then(|p| std::fs::canonicalize(p).ok());
    let mut ignores = outer_ignores(root);
    let notes = Arc::new(Mutex::new(WalkNotes {
        dirs: vec![(String::new(), stamp(root))],
        ignores: Vec::new(),
        skipped: Vec::new(),
    }));
    let mut walk = builder(root);
    let (seen, base) = (Arc::clone(&notes), root.to_path_buf());
    // The walk reads git's global excludes file itself, so it cannot say who hid a
    // path. Without a `!` rule, apply the file here instead, rooted as the walk roots
    // it, and count what it hides that the walk's own rules also hide.
    let cwd = std::env::current_dir().unwrap_or_default();
    let (global, _) = ignore::gitignore::GitignoreBuilder::new(&cwd).build_global();
    let count = !global.is_empty() && global.num_whitelists() == 0;
    if count {
        walk.git_global(false);
    }
    // One matcher of the walk's own rules per thread at a time: a hit that the
    // global file makes takes one from the pool, or builds it, and puts it back.
    let full = Mutex::new(Vec::new());
    let hidden = Arc::new(Mutex::new(Hidden::default()));
    let hid = Arc::clone(&hidden);
    walk.filter_entry(move |entry| {
        let d = is_dir(entry);
        if d && is_excluded(entry.path(), exclude.as_deref()) {
            return false;
        }
        // Only what the walk would index counts: no symlink.
        let indexed = d || entry.file_type().is_some_and(|t| t.is_file());
        if count && indexed && global.matched(entry.path(), d).is_ignore() {
            // The raw path, not its lossy name: `?` matches one byte of a
            // name that is not UTF-8.
            let rel = entry.path().strip_prefix(&base).unwrap_or(entry.path());
            if walk_hides(&full, &base, rel, d) {
                hid.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .record(rel, d);
                return false;
            }
        }
        if !d {
            return true;
        }
        let dir = entry.metadata().ok().map(|m| Stamp::of(&m));
        let rel = relative_path(&base, entry.path());
        let found: Vec<_> = ignore_files(entry.path())
            .filter_map(|(name, s)| Some((join_rel(&rel, name), Some(s?))))
            .collect();
        let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.dirs.push((rel, dir));
        seen.ignores.extend(found);
        true
    });
    let files = Mutex::new(Vec::new());
    let failed = Mutex::new(None);
    walk.build_parallel().run(|| {
        Box::new(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                // Only a listing error has a depth; an ignore file's is skipped, as rg does.
                // A directory that is gone was never there.
                Err(e)
                    if e.depth().is_some()
                        && e.io_error()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
                {
                    return ignore::WalkState::Continue;
                }
                Err(e) if e.depth().is_some() => {
                    let mut failed = failed.lock().unwrap_or_else(PoisonError::into_inner);
                    failed.get_or_insert(format!("error: cannot list folder {e}"));
                    return ignore::WalkState::Quit;
                }
                Err(e) => {
                    if verbose() {
                        crate::eprintln_whole!("warning: {e}");
                    }
                    return ignore::WalkState::Continue;
                }
            };
            if let Some(e) = entry.error()
                && verbose()
            {
                crate::eprintln_whole!("warning: {e}");
            }
            if entry.file_type().is_some_and(|t| t.is_file()) {
                let len = entry.metadata().map_or(0, |m| m.len());
                files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((relative_path(root, entry.path()), len));
            }
            ignore::WalkState::Continue
        })
    });
    if let Some(e) = failed.into_inner().unwrap_or_else(PoisonError::into_inner) {
        return Err(e);
    }
    let hidden = std::mem::take(&mut *hidden.lock().unwrap_or_else(PoisonError::into_inner));
    if let Some((rel, dir)) = &hidden.least
        && let Some(path) = ignore::gitignore::gitconfig_excludes_path()
    {
        let n = hidden.n;
        crate::eprintln_whole!(
            "warning: the global excludes file {} hides {n} {} from the index, such as {}{}",
            path.display(),
            if n == 1 { "entry" } else { "entries" },
            printable(&rel.to_string_lossy()),
            if *dir { "/" } else { "" }
        );
    }
    let mut rels = files.into_inner().unwrap_or_else(PoisonError::into_inner);
    rels.sort();
    let mut notes = std::mem::take(&mut *notes.lock().unwrap_or_else(PoisonError::into_inner));
    notes.dirs.sort_by(|a, b| a.0.cmp(&b.0));
    ignores.append(&mut notes.ignores);
    ignores.sort_by(|a, b| a.0.cmp(&b.0));
    notes.ignores = ignores;
    Ok((rels, notes))
}

/// Whether the walk's own rules hide `rel`, a path under the root, taking a
/// matcher from `pool` or building one from `base`.
fn walk_hides(
    pool: &Mutex<Vec<ignore::IncrementalIgnore>>,
    base: &Path,
    rel: &Path,
    dir: bool,
) -> bool {
    let spare = pool.lock().unwrap_or_else(PoisonError::into_inner).pop();
    let mut matcher = spare.unwrap_or_else(|| rules(base));
    let hides = matcher.matched(rel, dir).is_ignore();
    pool.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(matcher);
    hides
}

/// What the global excludes file hid from a walk: how many entries, and the
/// least of them by name, a folder after a file of the same name.
#[derive(Default)]
struct Hidden {
    n: usize,
    least: Option<(std::ffi::OsString, bool)>,
}

impl Hidden {
    fn record(&mut self, rel: &Path, dir: bool) {
        self.n += 1;
        let new = (rel.as_os_str(), dir);
        if self
            .least
            .as_ref()
            .is_none_or(|(least, d)| new < (least.as_os_str(), *d))
        {
            self.least = Some((rel.as_os_str().to_owned(), dir));
        }
    }
}

/// `name` with each control character escaped, so a name cannot start a line
/// of its own in a warning.
fn printable(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// The walk's count of what the global excludes file hides.
#[cfg(test)]
mod hidden_tests {
    use super::*;

    /// A rule of the walk matches the raw bytes of a name: `?` stands for one
    /// byte that is not UTF-8, which its lossy name does not match.
    #[cfg(unix)]
    #[test]
    fn walk_hides_matches_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::write(dir.join(".ignore"), "a?b.tmp\na[!x]c.tmp\n").unwrap();
        let pool = Mutex::new(Vec::new());
        for raw in [&b"a\xffb.tmp"[..], b"a\xffc.tmp"] {
            let name = Path::new(std::ffi::OsStr::from_bytes(raw));
            assert!(walk_hides(&pool, &dir, name, false), "{raw:?}");
        }
        assert!(!walk_hides(&pool, &dir, Path::new("a-b.txt"), false));
        assert_eq!(pool.lock().unwrap().len(), 1, "one matcher is pooled");
    }

    #[test]
    fn hidden_counts_every_entry_and_keeps_the_least() {
        let mut hidden = Hidden::default();
        for (rel, dir) in [("b/x.o", false), ("a", true), ("a", false), ("c.o", false)] {
            hidden.record(Path::new(rel), dir);
        }
        assert_eq!(hidden.n, 4);
        assert_eq!(hidden.least, Some(("a".into(), false)));
    }

    #[test]
    fn printable_escapes_control_characters_only() {
        assert_eq!(printable("a\nwarning: x\t.tmp"), "a\\nwarning: x\\t.tmp");
        assert_eq!(printable("dir/\u{e9}.tmp"), "dir/\u{e9}.tmp");
    }
}

/// What a walk of some directories found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Walked {
    /// Paths relative to the root, sorted.
    pub files: Vec<String>,
    /// The directories that could not be listed, each with why, sorted as
    /// `PATH: why` reads: what is under one is not in `files`. A directory
    /// that is gone is not one. The path is empty when the error has none.
    pub unlisted: Vec<(PathBuf, String)>,
}

/// The directory and the reason of the listing error `e`.
fn unlisted_of(e: &ignore::Error) -> (PathBuf, String) {
    match e {
        ignore::Error::WithDepth { err, .. } => unlisted_of(err),
        ignore::Error::WithPath { path, err } => (path.clone(), err.to_string()),
        e => (PathBuf::new(), e.to_string()),
    }
}

/// Paths relative to `root`, sorted, of every file under `under` the index
/// walk lists before its text check; a directory it cannot list is named
/// in [`Walked::unlisted`].
pub fn walk_paths(root: &Path, under: &Path, exclude: Option<&Path>) -> Walked {
    walk_changed(root, vec![under.to_path_buf()], exclude, |_| false)
}

/// Whether rg, told to search the directory `dir`, would read a file in it:
/// the walk lists one that is not binary, hidden or ignored. The directory
/// itself is never filtered, as in rg, whatever its name or its rules. A
/// file too large or unreadable counts: rg reads it and says why it cannot.
/// Else the first directory the walk could not list, and why: rg names it
/// and exits 2.
pub fn rg_reads_in(dir: &Path) -> Result<bool, (PathBuf, String)> {
    let mut unlisted = None;
    for entry in builder(dir).build() {
        match entry {
            Ok(entry) if entry.file_type().is_some_and(|t| t.is_file()) => {
                if !matches!(whole_text(entry.path()), Ok(false)) {
                    return Ok(true);
                }
            }
            Ok(_) => {}
            Err(e) => {
                // The OS's words, as rg's: this walk wraps them in its own.
                let (dir, mut why) = unlisted_of(&e);
                let mut cause: Option<&dyn std::error::Error> = e.io_error().map(|io| io as _);
                while let Some(c) = cause {
                    why = c.to_string();
                    cause = c.source();
                }
                unlisted.get_or_insert((dir, why));
            }
        }
    }
    unlisted.map_or(Ok(false), Err)
}

/// [`walk_paths`] under `under`, or none once it lists more than `limit`
/// files: the walk stops there.
pub fn walk_paths_within(root: &Path, under: &Path, limit: usize) -> Option<Walked> {
    walk_within(root, vec![under.to_path_buf()], None, |_| false, limit)
}

/// [`walk_paths`] under each of `dirs`, never descending into a directory
/// whose relative path `prune` holds.
pub fn walk_changed(
    root: &Path,
    dirs: Vec<PathBuf>,
    exclude: Option<&Path>,
    prune: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Walked {
    walk_within(root, dirs, exclude, prune, usize::MAX).unwrap_or_default()
}

/// [`walk_changed`], or none once it lists more than `limit` files.
fn walk_within(
    root: &Path,
    dirs: Vec<PathBuf>,
    exclude: Option<&Path>,
    prune: impl Fn(&str) -> bool + Send + Sync + 'static,
    limit: usize,
) -> Option<Walked> {
    if dirs.is_empty() {
        return Some(Walked::default());
    }
    // The walker never filters its roots.
    let mut matcher = rules(root);
    let mut seeds = dirs.into_iter().filter(|dir| {
        let rel = relative_path(root, dir);
        rel.is_empty() || !matcher.matched(&rel, true).is_ignore()
    });
    let Some(first) = seeds.next() else {
        return Some(Walked::default());
    };
    let mut walk = builder(&first);
    for seed in seeds {
        walk.add(seed);
    }
    let exclude = exclude.and_then(|p| std::fs::canonicalize(p).ok());
    let base = root.to_path_buf();
    walk.filter_entry(move |entry| {
        !is_dir(entry)
            || !is_excluded(entry.path(), exclude.as_deref())
                && !prune(&relative_path(&base, entry.path()))
    });
    let found = Mutex::new(Vec::new());
    let unlisted = Mutex::new(Vec::new());
    walk.build_parallel().run(|| {
        Box::new(|entry| {
            match entry {
                Ok(entry) if entry.file_type().is_some_and(|t| t.is_file()) => {
                    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
                    found.push(relative_path(root, entry.path()));
                    if found.len() > limit {
                        return ignore::WalkState::Quit;
                    }
                }
                // Only a listing error has a depth; an ignore file's is skipped,
                // as in `list`. A directory that is gone was never there.
                Err(e)
                    if e.depth().is_some()
                        && e.io_error()
                            .is_none_or(|io| io.kind() != std::io::ErrorKind::NotFound) =>
                {
                    let mut unlisted = unlisted.lock().unwrap_or_else(PoisonError::into_inner);
                    unlisted.push(unlisted_of(&e));
                }
                _ => {}
            }
            ignore::WalkState::Continue
        })
    });
    let mut files = found.into_inner().unwrap_or_else(PoisonError::into_inner);
    if files.len() > limit {
        return None;
    }
    files.sort_unstable();
    let mut unlisted = unlisted
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    unlisted.sort_by_cached_key(|(dir, why)| format!("{}: {why}", dir.display()));
    unlisted.dedup();
    Some(Walked { files, unlisted })
}

/// The walk's one default-verbosity line: what the per-file `warning:` lines
/// collapse to.
fn skip_summary(skipped: usize) -> String {
    format!(
        "skipped {skipped} non-text file(s) (binary or NUL); set FMGREP_VERBOSE=1 \
         or pass --verbose to list them"
    )
}

/// End of the batch starting at `at`: at least one document, then up to
/// [`READ_BATCH_DOCS`] of them or [`READ_BATCH_BYTES`], whichever comes first.
fn batch_end(rels: &[(String, u64)], at: usize) -> usize {
    let mut bytes = 0u64;
    let mut end = at;
    while end < rels.len() && end - at < READ_BATCH_DOCS {
        bytes = bytes.saturating_add(rels[end].1);
        end += 1;
        if bytes >= READ_BATCH_BYTES {
            break;
        }
    }
    end
}

/// A document's bytes and the stamp its handle had before the read.
type Read = (Vec<u8>, Stamp);

/// `fs::read`'s syscalls, with the fstat kept as the stamp. A file over
/// [`MAX_DOC_BYTES`] is not read: its bytes are empty. `None` is a file
/// that is gone.
fn read_doc(root: &Path, rel: &str) -> Result<Option<Read>, String> {
    use std::io::Read as _;
    let path = root.join(rel);
    let failed = |e: std::io::Error| format!("error: cannot read {}: {e}", path.display());
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(e)),
    };
    let stamp = Stamp::of(&file.metadata().map_err(failed)?);
    if stamp.len > MAX_DOC_BYTES {
        return Ok(Some((Vec::new(), stamp)));
    }
    let mut bytes = Vec::with_capacity(stamp.len as usize);
    file.read_to_end(&mut bytes).map_err(failed)?;
    Ok(Some((bytes, stamp)))
}

/// `batch`'s documents in `batch` order, read on the reads pool, `None` for
/// a file that is gone; the lowest-index failure wins. The initial walk
/// stops a batch at [`READ_BATCH_DOCS`] or after reaching [`READ_BATCH_BYTES`].
/// A shard reread submits its whole cut. Both use the reads pool for every
/// nonempty batch when available, so even a few large reads can overlap.
pub fn read_batch<T: Sync>(
    root: &Path,
    batch: &[T],
    rel: &(dyn Fn(&T) -> &str + Sync),
) -> Result<Vec<Option<Read>>, String> {
    pool::map(pool::Kind::Reads, batch, 0, |t| read_doc(root, rel(t)))
        .into_iter()
        .collect()
}

/// The indexable documents under `root`, bytes included.
#[cfg(test)]
pub fn discover_index_docs(root: &Path) -> Result<Vec<Document>, String> {
    let mut docs = Vec::new();
    for_each_index_doc(root, None, |path, text, _, _| {
        docs.push(Document {
            id: docs.len(),
            path: path.to_owned(),
            bytes: text.bytes,
        });
        Ok(())
    })?;
    Ok(docs)
}

/// The indexable documents under `root` without their bytes: the
/// [`for_each_index_doc`] walk, peak memory one file instead of the corpus.
pub fn discover_index_meta(root: &Path) -> Result<Vec<DocMeta>, String> {
    let mut metas = Vec::new();
    for_each_index_doc(root, None, |path, text, _, _| {
        metas.push(DocMeta {
            path: path.to_owned(),
            len: text.bytes.len() as u64,
        });
        Ok(())
    })?;
    Ok(metas)
}

/// Path of `path` relative to `root`, lossy-decoded for [`Document::path`].
/// `path` is always built by joining under `root`, so the prefix strip
/// succeeds; the file name is the fallback (never a panic).
fn relative_path(root: &Path, path: &Path) -> String {
    let file_name = Path::new(path.file_name().unwrap_or_default());
    let rel = path
        .strip_prefix(root)
        .unwrap_or(file_name)
        .to_string_lossy();
    // Only Windows separates with `\`; elsewhere it is part of a name.
    if cfg!(windows) {
        rel.replace('\\', "/")
    } else {
        rel.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique scratch dir.
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("fmgrep-discover-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn skip_summary_names_the_count_and_both_switches() {
        let line = skip_summary(70);
        assert!(line.starts_with("skipped 70 non-text file(s)"), "{line}");
        assert!(line.contains("FMGREP_VERBOSE=1"), "{line}");
        assert!(line.contains("--verbose"), "{line}");
        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn discover_recurses_and_sorts_by_relative_path() {
        let dir = scratch_dir("nested");
        std::fs::write(dir.join("b.c"), b"second").unwrap();
        std::fs::write(dir.join("a.c"), b"first").unwrap();
        std::fs::create_dir_all(dir.join("sub").join("nested")).unwrap();
        std::fs::write(dir.join("sub").join("c.c"), b"third").unwrap();
        std::fs::write(dir.join("sub").join("nested").join("d.c"), b"fourth").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["a.c", "b.c", "sub/c.c", "sub/nested/d.c"]);
        for (i, d) in docs.iter().enumerate() {
            assert_eq!(d.id, i);
        }
        assert_eq!(docs[0].bytes, b"first");
        assert_eq!(docs[3].bytes, b"fourth");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn discover_keeps_a_backslash_in_a_file_name() {
        let dir = scratch_dir("backslash");
        std::fs::write(dir.join("str\\\\escape.rs"), b"keep").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["str\\\\escape.rs"]);
        assert_eq!(discover_index_meta(&dir).unwrap()[0].path, paths[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_prunes_hidden_files_and_dirs() {
        let dir = scratch_dir("hidden");
        std::fs::write(dir.join("a.c"), b"keep").unwrap();
        std::fs::write(dir.join(".hidden"), b"prune").unwrap();
        std::fs::create_dir_all(dir.join(".hdir")).unwrap();
        std::fs::write(dir.join(".hdir").join("x.c"), b"pruned-subtree").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join(".hidden2"), b"prune").unwrap();
        std::fs::write(dir.join("sub").join("b.c"), b"keep").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["a.c", "sub/b.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_keeps_equal_basenames_in_different_subdirs() {
        let dir = scratch_dir("collision");
        std::fs::create_dir_all(dir.join("sub1")).unwrap();
        std::fs::create_dir_all(dir.join("sub2")).unwrap();
        std::fs::write(dir.join("sub1").join("a.c"), b"one").unwrap();
        std::fs::write(dir.join("sub2").join("a.c"), b"two").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].path, "sub1/a.c");
        assert_eq!(docs[0].bytes, b"one");
        assert_eq!(docs[1].path, "sub2/a.c");
        assert_eq!(docs[1].bytes, b"two");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_skips_nul_files_and_rejects_empty_or_missing() {
        let dir = scratch_dir("nul");
        std::fs::write(dir.join("a.c"), b"keep").unwrap();
        std::fs::write(dir.join("nul.bin"), b"has\x00nul").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("nul2.bin"), b"also\x00nul").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].path, "a.c");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(discover_index_docs(std::path::Path::new("/nonexistent-fmgrep-dir-xyz")).is_err());
        let empty = scratch_dir("empty");
        assert!(discover_index_docs(&empty).is_err());
        let _ = std::fs::remove_dir_all(&empty);

        // A tree whose every file is skipped (NUL or binary) is the
        // all-skipped Err branch.
        let all_nul = scratch_dir("all-nul");
        std::fs::write(all_nul.join("x.bin"), b"has\x00nul").unwrap();
        std::fs::write(all_nul.join("y.bin"), b"\x00").unwrap();
        assert!(discover_index_docs(&all_nul).is_err());
        let _ = std::fs::remove_dir_all(&all_nul);
        // Same when every file is control bytes around a NUL.
        let all_bin = scratch_dir("all-bin");
        std::fs::write(
            all_bin.join("x.bin"),
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0e\x7f\x00abc",
        )
        .unwrap();
        assert!(discover_index_docs(&all_bin).is_err());
        let _ = std::fs::remove_dir_all(&all_bin);
    }

    #[test]
    fn discover_skips_binary_fixtures_but_keeps_text_and_empties() {
        let dir = scratch_dir("binary-filter");
        std::fs::write(dir.join("a.c"), "printk — 日本語\n").unwrap();
        std::fs::write(dir.join("empty.c"), b"").unwrap();
        std::fs::write(dir.join("formfeed.c"), b"int x;\x0c\n").unwrap();
        // ELF-ish object (magic + NULs, like a real .o).
        let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
        elf.extend(vec![0u8; 64]);
        elf.extend_from_slice(b".text.symtab");
        std::fs::write(dir.join("o.o"), &elf).unwrap();
        // NUL-dense blob.
        std::fs::write(dir.join("blob.bin"), b"\x01binary\x00blob\x00dense").unwrap();
        std::fs::write(
            dir.join("utf16.c"),
            b"\xff\xfe#\x00i\x00n\x00c\x00l\x00u\x00d\x00e\x00",
        )
        .unwrap();
        // Control bytes with no NUL are text, as for rg.
        std::fs::write(
            dir.join("soup.bin"),
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0e\x7fabc",
        )
        .unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["a.c", "empty.c", "formfeed.c", "soup.bin", "utf16.c"]
        );
        assert_eq!(docs[4].bytes, b"#include");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_skips_a_file_over_the_doc_bound_unread() {
        let dir = scratch_dir("too-large");
        std::fs::write(dir.join("a.c"), b"keep").unwrap();
        let file = std::fs::File::create(dir.join("huge.log")).unwrap();
        file.set_len(MAX_DOC_BYTES + 1).unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["a.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn discover_skips_symlinks_like_rg() {
        use std::os::unix::fs::symlink;
        let dir = scratch_dir("symlink");
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real").join("a.c"), b"keep").unwrap();
        std::fs::write(dir.join("real").join("b.c"), b"keep").unwrap();
        symlink(dir.join("real"), dir.join("linkdir")).unwrap();
        symlink(dir.join("real").join("a.c"), dir.join("alias.c")).unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["real/a.c", "real/b.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether a directory above the scratch dirs holds `.git`, which makes
    /// every scratch tree part of a repository.
    fn scratch_in_a_repo() -> bool {
        let tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        tmp.ancestors().any(|d| d.join(".git").exists())
    }

    fn put(dir: &Path, files: &[(&str, &str)]) {
        for (rel, text) in files {
            std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.join(rel), text).unwrap();
        }
    }

    fn indexed(dir: &Path) -> Vec<String> {
        discover_index_meta(dir)
            .unwrap()
            .into_iter()
            .map(|m| m.path)
            .collect()
    }

    #[test]
    fn discover_follows_ignore_files_like_rg() {
        let dir = scratch_dir("ignores");
        std::fs::create_dir_all(dir.join(".git/info")).unwrap();
        put(
            &dir,
            &[
                (".gitignore", "ig/\n*.log\n!keep.log\np.c\n"),
                (".ignore", "!p.c\n!.wl.c\n"),
                (".rgignore", "rg.c\n"),
                (".git/info/exclude", "ex.c\n"),
                ("a.c", "keep"),
                ("ig/x.c", "ignored dir"),
                ("x.log", "ignored"),
                ("keep.log", "whitelisted"),
                ("p.c", ".ignore over .gitignore"),
                ("rg.c", "ignored"),
                ("ex.c", "ignored"),
                (".wl.c", "whitelisted hidden file"),
                (".hidden.c", "hidden"),
                ("sub/.gitignore", "n.c\n"),
                ("sub/n.c", "ignored"),
                ("sub/m.c", "keep"),
            ],
        );
        assert_eq!(
            indexed(&dir),
            [".wl.c", "a.c", "keep.log", "p.c", "sub/m.c"]
        );
        let notes = for_each_index_doc(&dir, None, |_, _, _, _| Ok(())).unwrap();
        let dirs: Vec<&str> = notes.dirs.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(dirs, ["", "sub"], "ignored dirs are never listed");
        assert_eq!(walk_paths(&dir, &dir, None).files, indexed(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_reads_ignore_files_above_the_root() {
        let dir = scratch_dir("parent-ignores");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        put(
            &dir,
            &[
                (".gitignore", "*.gen\n/sub/top.c\n"),
                (".ignore", "*.tmp\n"),
                ("sub/a.c", "keep"),
                ("sub/b.gen", "ignored"),
                ("sub/c.tmp", "ignored"),
                ("sub/top.c", "ignored"),
            ],
        );
        assert_eq!(indexed(&dir.join("sub")), ["a.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_applies_gitignore_only_in_a_repo() {
        if scratch_in_a_repo() {
            return;
        }
        let dir = scratch_dir("no-repo");
        put(
            &dir,
            &[
                (".gitignore", "*.gen\n"),
                (".ignore", "*.tmp\n"),
                ("a.c", "keep"),
                ("b.gen", "kept"),
                ("c.tmp", "ignored"),
            ],
        );
        assert_eq!(indexed(&dir), ["a.c", "b.gen"]);
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert_eq!(indexed(&dir), ["a.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Anti-divergence gate: the bytes-free enumeration must name exactly the
    /// same documents, in the same order, on every fixture shape above.
    #[test]
    fn meta_enumeration_equals_docs_enumeration() {
        let dir = scratch_dir("meta-vs-docs");
        std::fs::write(dir.join("a.c"), b"printk hello").unwrap();
        std::fs::write(dir.join("empty.c"), b"").unwrap();
        std::fs::write(dir.join("nul.bin"), b"has\x00nul").unwrap();
        std::fs::write(
            dir.join("soup.bin"),
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0e\x7f\x00abc",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("b.c"), b"kmalloc").unwrap();
        std::fs::write(dir.join(".hidden.c"), b"printk").unwrap();
        let docs = discover_index_docs(&dir).unwrap();
        let metas = discover_index_meta(&dir).unwrap();
        assert_eq!(docs.len(), metas.len());
        for (d, m) in docs.iter().zip(metas.iter()) {
            assert_eq!(d.path, m.path);
            assert_eq!(d.bytes.len() as u64, m.len);
        }
        assert_eq!(
            metas.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
            vec!["a.c", "empty.c", "sub/b.c"]
        );
        // Both enumerations reject the same degenerate trees.
        let empty = scratch_dir("meta-empty");
        assert!(discover_index_meta(&empty).is_err());
        assert!(discover_index_docs(&empty).is_err());
        let _ = std::fs::remove_dir_all(&empty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parallelism is a read strategy, not a walk: the documents, their ids
    /// and their bytes must be the sequential walk's whatever the thread
    /// count, over more than two batches.
    #[test]
    fn parallel_reads_match_the_sequential_walk() {
        let dir = scratch_dir("parallel-reads");
        let n = READ_BATCH_DOCS * 2 + 3;
        for i in 0..n {
            std::fs::write(dir.join(format!("f{i:04}.c")), format!("printk {i}\n")).unwrap();
        }
        let mut rels: Vec<(String, u64)> = (0..n)
            .map(|i| {
                let rel = format!("f{i:04}.c");
                let len = std::fs::metadata(dir.join(&rel)).unwrap().len();
                (rel, len)
            })
            .collect();
        rels.sort();
        assert!(batch_end(&rels, 0) < rels.len());
        fn rel((r, _): &(String, u64)) -> &str {
            r
        }
        let one: Vec<_> = (rels.iter())
            .map(|r| read_doc(&dir, rel(r)))
            .collect::<Result<_, _>>()
            .unwrap();
        let many = read_batch(&dir, &rels, &rel).unwrap();
        assert_eq!(one, many);
        let docs = discover_index_docs(&dir).unwrap();
        assert_eq!(docs.len(), n);
        for (i, doc) in docs.iter().enumerate() {
            assert_eq!(doc.id, i);
            assert_eq!(doc.path, rels[i].0);
            assert_eq!(Some(&doc.bytes), one[i].as_ref().map(|r| &r.0));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reads race, the reported failure does not: it is the lowest-index one,
    /// the failure the sequential walk hit first.
    #[test]
    fn a_batch_reports_its_lowest_read_failure() {
        let dir = scratch_dir("read-failure");
        std::fs::write(dir.join("big.c"), vec![b'x'; 8 << 20]).unwrap();
        let mut rels = vec!["big.c".to_string()];
        for i in 1..64 {
            let rel = format!("shut-{i:02}.c");
            let path = dir.join(&rel);
            // Opens, but cannot be read, whoever runs the test.
            std::fs::create_dir(&path).unwrap();
            rels.push(rel);
        }
        for slice in [&rels[..], &rels[..3]] {
            let err =
                read_batch(&dir, slice, &String::as_str).expect_err("unreadable files must fail");
            assert!(err.contains("shut-01.c"), "len={} got: {err}", slice.len());
        }
        // A missing file is not a failure: it comes back as `None`.
        let mixed = ["big.c".to_string(), "gone.c".to_string()];
        let read = read_batch(&dir, &mixed, &String::as_str).unwrap();
        assert_eq!(
            read.iter().map(Option::is_some).collect::<Vec<_>>(),
            [true, false]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file deleted after the walk listed it is left out, as if it had been
    /// deleted before the run: not yielded, not a skip, and not an error.
    #[test]
    fn a_file_deleted_after_the_listing_is_left_out() {
        let dir = scratch_dir("vanished");
        let n = READ_BATCH_DOCS * 2 + 3;
        let gone = [READ_BATCH_DOCS + 5, n - 1];
        for i in 0..n {
            std::fs::write(dir.join(format!("f{i:04}.c")), format!("printk {i}\n")).unwrap();
        }
        let mut seen = Vec::new();
        let notes = for_each_index_doc(&dir, None, |path, _, _, _| {
            if seen.is_empty() {
                for i in gone {
                    std::fs::remove_file(dir.join(format!("f{i:04}.c"))).unwrap();
                }
            }
            seen.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        let want: Vec<String> = (0..n)
            .filter(|i| !gone.contains(i))
            .map(|i| format!("f{i:04}.c"))
            .collect();
        assert_eq!(seen, want);
        assert!(notes.skipped.is_empty(), "{:?}", notes.skipped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamp_matches_metadata_and_a_reread_agrees_with_walk() {
        let dir = scratch_dir("stamps");
        std::fs::write(dir.join("a.c"), b"printk").unwrap();
        std::fs::write(dir.join("b.c"), b"").unwrap();
        let mut walked = Vec::new();
        for_each_index_doc(&dir, None, |path, text, stamp, read| {
            let meta = std::fs::metadata(dir.join(path)).unwrap();
            assert_eq!(stamp, Stamp::of(&meta), "{path}");
            assert_eq!((stamp.len, read), (text.bytes.len() as u64, stamp.len));
            walked.push((path.to_owned(), text.bytes, stamp));
            Ok(())
        })
        .unwrap();
        let rels: Vec<String> = walked.iter().map(|(p, _, _)| p.clone()).collect();
        let reread = read_batch(&dir, &rels, &String::as_str).unwrap();
        for ((_, bytes, stamp), got) in walked.iter().zip(&reread) {
            let got = got.as_ref().unwrap();
            assert_eq!((bytes, stamp), (&got.0, &got.1));
        }
        let gone = ["gone.c".to_string()];
        let none = read_batch(&dir, &gone, &String::as_str).unwrap();
        assert_eq!(none, [None]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_stamps_names_as_stat_does() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("d/e")).unwrap();
        std::fs::write(real.join("f.txt"), b"text").unwrap();
        std::os::unix::fs::symlink("d", real.join("to-d")).unwrap();
        std::os::unix::fs::symlink("f.txt", real.join("to-f")).unwrap();
        std::os::unix::fs::symlink("nowhere", real.join("broken")).unwrap();
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        for root in [&real, &linked] {
            let tree = Root::open(root);
            assert!(tree.dir.is_some(), "{root:?} is held open: statted by name");
            for rel in [
                "d", "d/e", "f.txt", "to-d", "to-f", "broken", "missing", "d/none", "a\0b",
            ] {
                let dir = stat_path(&root.join(rel), false).filter(|&(dir, _)| dir);
                assert_eq!(tree.dir(rel), dir.map(|(_, s)| s), "dir {rel} of {root:?}");
                let file = stat_path(&root.join(rel), true).map(|(_, s)| s);
                assert_eq!(tree.file(rel), file, "file {rel} of {root:?}");
            }
            let own = std::fs::metadata(root).unwrap();
            assert_eq!(tree.dir(""), Some(Stamp::of(&own)), "the root of {root:?}");
        }
        assert_eq!(Root::open(&real.join("missing")).dir(""), None);
        let file = Root::open(&real.join("f.txt"));
        assert!(file.dir.is_none(), "a file is no root descriptor");
        assert_eq!(file.dir(""), None, "a file is no dir");
        // A root that cannot be opened (no read permission) is statted by
        // its path, and answers as the others do.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o311)).unwrap();
        let shut = Root::open(&real);
        if shut.dir.is_none() {
            for rel in ["d", "d/e", "f.txt", "to-d", "to-f", "broken", "missing"] {
                let dir = stat_path(&real.join(rel), false).filter(|&(dir, _)| dir);
                assert_eq!(
                    shut.dir(rel),
                    dir.map(|(_, s)| s),
                    "dir {rel} of a shut root"
                );
                let file = stat_path(&real.join(rel), true).map(|(_, s)| s);
                assert_eq!(shut.file(rel), file, "file {rel} of a shut root");
            }
        }
        // (A process that ignores permissions, root, opens it: nothing to test.)
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn meta_len_matches_filesystem_metadata() {
        let dir = scratch_dir("meta-len");
        std::fs::write(dir.join("a.c"), vec![b'x'; 4096]).unwrap();
        std::fs::write(dir.join("b.c"), b"").unwrap();
        let metas = discover_index_meta(&dir).unwrap();
        assert_eq!(metas.len(), 2);
        for m in &metas {
            let on_disk = std::fs::metadata(dir.join(&m.path)).unwrap().len();
            assert_eq!(m.len, on_disk, "{}", m.path);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minus its binary files, the free walk lists what the index walk
    /// indexes, in order, whatever the thread count.
    #[test]
    fn walk_paths_equals_the_index_walk_before_its_text_check() {
        let dir = scratch_dir("walk-paths");
        std::fs::write(dir.join("a.c"), b"printk").unwrap();
        std::fs::write(dir.join("nul.bin"), b"has\x00nul").unwrap();
        std::fs::write(dir.join(".hidden.c"), b"printk").unwrap();
        std::fs::create_dir_all(dir.join(".hdir")).unwrap();
        std::fs::write(dir.join(".hdir").join("x.c"), b"pruned").unwrap();
        std::fs::create_dir_all(dir.join("sub").join("nested")).unwrap();
        std::fs::write(dir.join("sub").join("b.c"), b"kmalloc").unwrap();
        std::fs::write(dir.join("sub").join("nested").join("d.c"), b"deep").unwrap();
        std::fs::create_dir_all(dir.join("idx")).unwrap();
        std::fs::write(dir.join("idx").join("manifest.json"), b"{}").unwrap();
        std::fs::write(dir.join(".ignore"), b"*.skip\n").unwrap();
        std::fs::write(dir.join("sub").join("x.skip"), b"ignored").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("sub"), dir.join("linkdir")).unwrap();
            std::os::unix::fs::symlink(dir.join("a.c"), dir.join("alias.c")).unwrap();
        }
        let exclude = dir.join("idx");
        let mut indexed = Vec::new();
        for_each_index_doc(&dir, Some(&exclude), |path, _, _, _| {
            indexed.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        let walked = walk_paths(&dir, &dir, Some(&exclude)).files;
        let text: Vec<String> = walked
            .iter()
            .filter(|p| !p.ends_with(".bin"))
            .cloned()
            .collect();
        assert_eq!(text, indexed);
        assert!(walked.contains(&"nul.bin".to_string()));
        assert_eq!(
            walk_paths(&dir, &dir.join("sub"), None).files,
            ["sub/b.c", "sub/nested/d.c"]
        );
        // A seed deleted since is no listing error.
        assert_eq!(
            walk_paths(&dir, &dir.join("missing"), None),
            Walked::default()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn walk_notes_record_dirs_and_skip_non_text_files() {
        use std::os::unix::fs::symlink;
        let dir = scratch_dir("walk-dirs");
        for (rel, bytes) in [
            ("a.c", &b"keep"[..]),
            ("nul.bin", b"has\x00nul"),
            (
                "soup.bin",
                b"\x01\x02\x03\x04\x05\x06\x07\x08\x0b\x0e\x7f\x00abc",
            ),
            ("sub/b.c", b"keep"),
            ("sub/deep/c.c", b"keep"),
            (".hdir/x.c", b"pruned"),
            ("idx/manifest.json", b"{}"),
            ("links/l.c", b"keep"),
        ] {
            std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.join(rel), bytes).unwrap();
        }
        symlink(dir.join("sub"), dir.join("links/linkdir")).unwrap();
        symlink(dir.join("nul.bin"), dir.join("bin-alias.o")).unwrap();
        let mut kept = Vec::new();
        let notes = for_each_index_doc(&dir, Some(&dir.join("idx")), |rel, _, _, _| {
            kept.push(rel.to_owned());
            Ok(())
        })
        .unwrap();
        let stamp = |rel: &str| {
            Some(Stamp::of(
                &std::fs::symlink_metadata(dir.join(rel)).unwrap(),
            ))
        };
        let want = [
            ("", stamp("")),
            ("links", stamp("links")),
            ("sub", stamp("sub")),
            ("sub/deep", stamp("sub/deep")),
        ];
        assert_eq!(notes.dirs, want.map(|(r, s)| (r.to_string(), s)));
        assert_eq!(kept, ["a.c", "links/l.c", "sub/b.c", "sub/deep/c.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_notes_record_ignore_files() {
        let dir = scratch_dir("walk-ignores");
        put(
            &dir,
            &[
                ("a.c", "keep"),
                ("sub/.rgignore", "*.gen\n"),
                ("sub/b.c", "keep"),
                ("skip/.gitignore", "x\n"),
                ("skip/c.c", "keep"),
            ],
        );
        std::fs::write(dir.join(".ignore"), b"*.tmp\nskip/\n").unwrap();
        let notes = for_each_index_doc(&dir, None, |_, _, _, _| Ok(())).unwrap();
        let stamp = |rel: &str| Some(Stamp::of(&std::fs::metadata(dir.join(rel)).unwrap()));
        let rows: Vec<&(String, Option<Stamp>)> = notes
            .ignores
            .iter()
            .filter(|(rel, _)| !rel.starts_with("../") && !rel.starts_with('/'))
            .collect();
        let want = [
            (".git/info/exclude", None),
            (".gitignore", None),
            (".ignore", stamp(".ignore")),
            (".rgignore", None),
            ("sub/.rgignore", stamp("sub/.rgignore")),
        ]
        .map(|(rel, s)| (rel.to_string(), s));
        assert_eq!(rows, want.iter().collect::<Vec<_>>());
        let depth = std::fs::canonicalize(&dir).unwrap().ancestors().count();
        let above = notes
            .ignores
            .iter()
            .filter(|(rel, _)| rel.starts_with("../"))
            .count();
        assert_eq!(above, 4 * (depth - 1), "each ancestor's, present or not");
        assert!(notes.ignores.is_sorted_by(|a, b| a.0 < b.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_changed_lists_nothing_under_an_ignored_seed() {
        let dir = scratch_dir("ignored-seed");
        put(
            &dir,
            &[
                (".ignore", "ig/\n"),
                ("ig/deep/a.c", "ignored"),
                (".hdir/b.c", "hidden"),
                ("ok/c.c", "keep"),
            ],
        );
        let seeds = vec![
            dir.join("ig"),
            dir.join("ig/deep"),
            dir.join(".hdir"),
            dir.join("ok"),
        ];
        assert_eq!(walk_changed(&dir, seeds, None, |_| false).files, ["ok/c.c"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_changed_descends_only_unrecorded_dirs() {
        let dir = scratch_dir("walk-changed");
        for rel in [
            "top.c",
            "sub/a.c",
            "sub/old/o.c",
            "sub/new/n.c",
            "sub/new/deep/d.c",
            "sub/idx/m.json",
        ] {
            std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.join(rel), b"text").unwrap();
        }
        let old = |rel: &str| rel == "sub/old";
        let exclude = dir.join("sub/idx");
        let got = walk_changed(&dir, vec![dir.join("sub")], Some(&exclude), old).files;
        assert_eq!(got, ["sub/a.c", "sub/new/deep/d.c", "sub/new/n.c"]);
        let seeds = vec![dir.join("sub/old"), dir.join("sub")];
        let got = walk_changed(&dir, seeds, Some(&exclude), old).files;
        assert_eq!(
            got,
            ["sub/a.c", "sub/new/deep/d.c", "sub/new/n.c", "sub/old/o.c"]
        );
        let all = walk_changed(&dir, vec![dir.clone()], None, |_| false);
        assert_eq!(all, walk_paths(&dir, &dir, None));
        assert_eq!(all.files.len(), 6);
        assert_eq!(
            walk_changed(&dir, Vec::new(), None, |_| false),
            Walked::default()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory the walk cannot list is named, with why, and what is
    /// around it is still listed; one that is gone is not named.
    #[cfg(unix)]
    #[test]
    fn walk_changed_names_the_dirs_it_cannot_list() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch_dir("unlisted");
        put(
            &dir,
            &[("a.c", "text"), ("shut/b.c", "text"), ("ok/c.c", "text")],
        );
        let shut = dir.join("shut");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let walked = walk_changed(&dir, vec![dir.clone(), dir.join("gone")], None, |_| false);
        let readable = std::fs::read_dir(&shut).is_ok();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            println!("skipped: the directory can be listed (running as root)");
            return;
        }
        assert_eq!(walked.files, ["a.c", "ok/c.c"]);
        assert_eq!(
            walked.unlisted,
            [(shut, "Permission denied (os error 13)".to_owned())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The check of a PATH holds a chunk of a file at a time, never all of
    /// it: a binary file is known by its head, a late NUL by a scan.
    #[test]
    fn rg_reads_in_never_holds_a_whole_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let zeros = std::fs::File::create(dir.join("zeros.bin")).unwrap();
        zeros.set_len(64 << 20).unwrap();
        let mut late = vec![b'x'; 8 << 20];
        *late.last_mut().unwrap() = 0;
        std::fs::write(dir.join("late.bin"), &late).unwrap();
        drop(late);
        let (reads, held) = crate::tests::support::held_at_most(|| rg_reads_in(dir));
        assert_eq!(reads, Ok(false));
        assert!(held < 1 << 20, "held {held} bytes");
    }

    fn wild(term: &[&str], path: &[&str]) -> bool {
        fn name(p: &[u8], n: &[u8]) -> bool {
            match (p.first(), n.first()) {
                (None, None) => true,
                (Some(b'*'), _) => name(&p[1..], n) || (!n.is_empty() && name(p, &n[1..])),
                (Some(b'?'), Some(_)) => name(&p[1..], &n[1..]),
                (Some(a), Some(b)) => a == b && name(&p[1..], &n[1..]),
                _ => false,
            }
        }
        match term.split_first() {
            None => path.is_empty(),
            Some((&"**", [])) => !path.is_empty(),
            Some((&"**", rest)) => (0..=path.len()).any(|i| wild(rest, &path[i..])),
            Some((t, r)) => path
                .split_first()
                .is_some_and(|(n, m)| name(t.as_bytes(), n.as_bytes()) && wild(r, m)),
        }
    }

    #[test]
    fn what_a_term_hides_is_ignored_by_the_walk() {
        let mut s = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as usize % n
        };
        let names = [
            "a", "b", "ab", "bb", "out", ".x", "*", "a*", "*b", "?", "a?", "**", "o*t",
        ];
        let plain = ["a", "b", "ab", "bb", "out", ".x", "a.o"];
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("rules");
        let mut checked = 0;
        for _ in 0..4000 {
            let dir = ["", "a", "a/b"][next(3)];
            let parts: Vec<_> = (0..1 + next(3)).map(|_| names[next(13)]).collect();
            let (a, b) = (["", "/"][next(2)], ["", "/"][next(2)]);
            let line = format!("{a}{}{b}", parts.join("/"));
            let l = line.as_bytes();
            let text = match next(6) {
                0 => [l, b"\n"].concat(),
                1 => ["\u{feff}".as_bytes(), l, b"\n"].concat(),
                2 => ["\u{feff}\u{feff}".as_bytes(), l].concat(),
                3 => [b"\xff\n", l, b"\n"].concat(),
                4 => [l, b"\n\xff\n!a\nout/\n"].concat(),
                _ => [b"b\n", l, b"\r\n\xC3"].concat(),
            };
            let Some(terms) = fmgrep_watchman::prune::translate([(dir, &*text)]) else {
                continue;
            };
            std::fs::write(&file, &text).unwrap();
            let base = Path::new("/r").join(dir);
            let mut b = ignore::gitignore::GitignoreBuilder::new(&base);
            let _ = b.add(&file);
            let rules = b.build().unwrap();
            let prefix: Vec<_> = dir.split('/').filter(|d| !d.is_empty()).collect();
            for _ in 0..40 {
                let path: Vec<_> = (0..1 + next(4)).map(|_| plain[next(7)]).collect();
                let full: Vec<_> = prefix.iter().chain(&path).copied().collect();
                for t in &terms {
                    if wild(&t.split('/').collect::<Vec<_>>(), &full) {
                        checked += 1;
                        let p = base.join(path.join("/"));
                        assert!(rules.matched_path_or_any_parents(p, false).is_ignore());
                    }
                }
            }
        }
        assert!(checked > 500, "{checked}");
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    /// A checkout from `path=text|path=text` (`;` in a text is a line break),
    /// and the paths of its ignore files.
    fn layout(spec: &str) -> (tempfile::TempDir, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let mut names = Vec::new();
        for file in spec.split('|') {
            let (path, text) = file.split_once('=').unwrap();
            let full = tmp.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text.replace(';', "\n") + "\n").unwrap();
            if fmgrep_watchman::prune::ignore_file_basename(path.rsplit('/').next().unwrap())
                .is_some()
            {
                names.push(path.to_owned());
            }
        }
        (tmp, names)
    }

    fn terms_of(tmp: &tempfile::TempDir, names: &[String]) -> Option<Vec<String>> {
        let exclude = tmp.path().join(".git/info/exclude").display().to_string();
        prune_terms(tmp.path(), names, Some(&exclude), None)
    }

    /// What the comparison with the walk below cannot show: the terms.
    #[test]
    fn terms_of_rules_that_name_a_directory_to_skip() {
        let cases: &[(&str, Option<&str>)] = &[
            // A glob rule hides its directory from the walk as well.
            (
                ".gitignore=bazel-*/|bazel-out/.gitignore=!k",
                Some("**/bazel-*/**"),
            ),
            (".gitignore=a/b/|a/b/.gitignore=!k", Some("a/b/**")),
            // a/b/ is anchored at the root: x/a/b is entered, its file is read.
            (".gitignore=a/b/|x/a/b/.gitignore=!k", None),
            // A hidden directory that no rule ignores is entered.
            (".gitignore=out/|.github/.gitignore=!out/", None),
            // out/** leaves out/.gitignore in force, and `!sub/` enters out/sub.
            (
                ".gitignore=out/**|out/.gitignore=!sub/|out/sub/.gitignore=x/",
                None,
            ),
        ];
        for (spec, want) in cases {
            let (tmp, names) = layout(spec);
            let terms = terms_of(&tmp, &names).map(|t| t.join(","));
            assert_eq!(terms.as_deref(), *want, "{spec}");
        }
    }

    #[test]
    fn case_variants_are_read_when_the_walk_can_open_the_canonical_name() {
        let (tmp, names) =
            layout(".gitignore=out/**|out/.Ignore=!keep/;!keep/**|out/keep/a=needle");
        let aliases = tmp.path().join("out/.ignore").exists();
        let want = if aliases {
            None
        } else {
            Some(vec!["out/**".to_owned()])
        };
        assert_eq!(terms_of(&tmp, &names), want);
        let folds = fmgrep_watchman::prune::FOLDS_CASE;
        assert_eq!(ignore_file_dir("out/.Ignore"), folds.then_some("out"));
        assert_eq!(ignore_file_dir(".Gitignore"), folds.then_some(""));
        assert_eq!(ignore_file_dir("out/.ignore"), Some("out"));
        assert_eq!(
            walked(tmp.path()).0.iter().any(|p| p == "out/keep/a"),
            aliases
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_ignore_file_leaves_no_terms_unless_the_walk_skips_it() {
        use std::os::unix::fs::PermissionsExt as _;
        for (rule, want) in [("out/", None), ("pkg/", Some("**/pkg/**"))] {
            let (tmp, names) = layout(&format!(".gitignore={rule}|pkg/.gitignore=gen/"));
            let file = tmp.path().join("pkg/.gitignore");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o0)).unwrap();
            if std::fs::read(&file).is_ok() {
                return; // root reads it anyway
            }
            let terms = terms_of(&tmp, &names).map(|t| t.join(","));
            assert_eq!(terms.as_deref(), want, "{rule:?}");
        }
    }

    /// The files and directories that `ignore` walks as ripgrep does: ignore
    /// files, hidden files included, no global rules, no parent directories.
    fn walked(top: &Path) -> (Vec<String>, Vec<String>) {
        let (mut files, mut dirs) = (Vec::new(), vec![String::new()]);
        let walk = ignore::WalkBuilder::new(top)
            .hidden(false)
            .parents(false)
            .git_global(false)
            .add_custom_ignore_filename(".rgignore")
            .filter_entry(|e| e.file_name() != ".git")
            .build();
        for entry in walk.map(Result::unwrap) {
            let rel = entry.path().strip_prefix(top).unwrap().to_str().unwrap();
            match entry.file_type().unwrap().is_file() {
                true => files.push(rel.to_owned()),
                false if !rel.is_empty() => dirs.push(rel.to_owned()),
                false => {}
            }
        }
        (files, dirs)
    }

    /// Whether a term hides `path` (a file): watchman globs as gitignore-style
    /// overrides, which match a path below `X/**` and not `X` itself.
    fn pruned(terms: &[String], path: &str) -> bool {
        let mut globs = ignore::overrides::OverrideBuilder::new("");
        for term in terms {
            globs.add(term).unwrap();
        }
        globs.build().unwrap().matched(path, false).is_whitelist()
    }

    #[test]
    fn pruned_paths_are_never_searched() {
        let prunes = [
            ".gitignore=out/;.venv/|out/.gitignore=!keep|out/keep=x|.venv/lib/a.py=x|src/main.rs=x",
            ".gitignore=/out/|out/a=x|src/out/a=x|src/out/.gitignore=inner/|src/out/inner/b=x",
            ".gitignore=build/|pkg/.gitignore=gen/;build/|pkg/gen/a=x|pkg/gen/.gitignore=!z|pkg/build/.ignore=!z|pkg/src/a=x|build/pkg/.gitignore=src/",
            ".gitignore=build\u{c};out/|build\u{c}/a=x|build/.gitignore=!k|.ignore=pad\u{a0}|pad\u{a0}/b=x|pad/.gitignore=!k|out/c=x",
            ".ignore=tmp|tmp/.rgignore=!q|tmp/q=x|d/tmp=x|d/.gitignore=logs/|d/logs/l=x",
            // A rule that is no term still hides its directory from the walk.
            ".gitignore={x}/;out\t;keep/|x/.gitignore=!k|out/.gitignore=!k|keep/.gitignore=!k",
            ".gitignore=out/\r;build\r|out/.gitignore=!k|build/.ignore=!k|out/a=x",
            ".gitignore=out\u{a0};keep/|out/.gitignore=!k|keep/a=x",
            ".gitignore=out/**|out/.gitignore=x/|out/sub/.gitignore=!keep|out/x/.gitignore=!keep|out/sub/a=x",
        ];
        // Layouts that must read a file with a `!`: no terms.
        let reads = [
            ".gitignore=out/**|out/.gitignore=!keep",
            ".gitignore=/out/**|out/.gitignore=!keep",
            ".gitignore={x}/;logs/|{x}/.gitignore=!k",
            ".gitignore=out\t|Out/.gitignore=!k",
            ".gitignore=out\r;keep/|out\r/.gitignore=!k",
            ".gitignore=out\u{a0};keep/|out\u{a0}/.gitignore=!k",
            ".gitignore=out/|.ignore=!out/|out/.gitignore=!k",
            ".gitignore=out/|.rgignore=!out/|out/.gitignore=!k",
            ".gitignore=out/|a/.gitignore=!/out/|out/.gitignore=!k",
        ];
        let layouts = prunes.iter().map(|s| (s, true));
        for (spec, prunes) in layouts.chain(reads.iter().map(|s| (s, false))) {
            let (tmp, names) = layout(spec);
            let terms = terms_of(&tmp, &names);
            let (searched, dirs) = walked(tmp.path());
            assert!(!searched.is_empty(), "{spec}");
            let some = terms.as_ref().is_some_and(|t| !t.is_empty());
            assert_eq!(some, prunes, "{spec}: {terms:?}");
            // The ignore files kept are the ones in a directory the walk
            // enters, no more and no fewer, so the cap and the `!` rule only
            // see what ripgrep reads.
            let kept = reachable_ignore_files(tmp.path(), &names, None);
            for name in &names {
                let dir = name.rsplit_once('/').map_or("", |(d, _)| d);
                assert_eq!(
                    dirs.iter().any(|d| d == dir),
                    kept.contains(name),
                    "{name} in {spec}"
                );
            }
            for path in searched.iter().filter(|_| some) {
                let ignore_file =
                    fmgrep_watchman::prune::is_ignore_file(path.rsplit('/').next().unwrap());
                let terms = terms.as_deref().unwrap();
                assert!(
                    ignore_file || !pruned(terms, path),
                    "{path} is searched but pruned by {terms:?} in {spec}"
                );
            }
        }
    }
}
