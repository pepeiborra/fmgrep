//! What the files layout knows of each file since indexing: fresh, stale
//! (scanned in full), gone (excluded), ignored (excluded silently: an ignore
//! rule now skips it) or added (not in the manifest; scanned in full).
//! Watchman and the saved baseline, when they can say, name what to
//! re-check instead of the stat pass and discovery.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};

use crate::Stamp;
use crate::diagnostic::Diagnostic;
use crate::manifest::{Checked, EndTable, FileTable, Paths};

mod added;
pub mod cache;
mod journal;
mod recorded;

pub use journal::{
    FNV_BASIS, Index, Of, Pinned, Remembered, Token, fnv_with, ignore_files, not_due, pin, pinned,
    record_path, recorded, remember, remembered, request_watch, unsaid,
};
pub use recorded::{Recorded, write_walk};
use recorded::{direct, outermost};

/// Per-doc mtimes and UTF-16 file lengths of a files-layout index, at the
/// index root.
pub const DOCS_STAMPS: &str = "docs.stamps";

/// Write `docs.stamps`: one little-endian i64 mtime (ns) per doc, then a
/// little-endian `(u64 id, u64 file length)` per doc decoded from UTF-16.
pub fn write_stamps(output: &Path, mtimes: &[i64], file_lens: &[(u64, u64)]) -> Result<(), String> {
    let path = output.join(DOCS_STAMPS);
    let failed = |e: std::io::Error| format!("error: cannot write {}: {e}", path.display());
    let file = std::fs::File::create(&path).map_err(failed)?;
    let mut out = std::io::BufWriter::new(file);
    for m in mtimes {
        out.write_all(&m.to_le_bytes()).map_err(failed)?;
    }
    for (id, len) in file_lens {
        out.write_all(&id.to_le_bytes()).map_err(failed)?;
        out.write_all(&len.to_le_bytes()).map_err(failed)?;
    }
    out.flush().map_err(failed)
}

/// The mapped `docs.stamps`.
pub struct Stamps {
    /// None: no indexed doc.
    map: Option<memmap2::Mmap>,
    /// `(id, file length)` per doc decoded from UTF-16, ascending.
    utf16: Vec<(u64, u64)>,
}

impl Stamps {
    /// Map `docs.stamps` under `index_dir`; a size or a UTF-16 table other
    /// than [`write_stamps`] writes for `num_docs` is refused.
    pub fn open(index_dir: &Path, num_docs: usize) -> Result<Self, String> {
        let path = index_dir.join(DOCS_STAMPS);
        let failed = |e: std::io::Error| format!("error: cannot read {}: {e}", path.display());
        let file = std::fs::File::open(&path).map_err(failed)?;
        // Safety: the index is read-only while loaded, as `blobs.shard` is.
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(failed)?;
        let tampered = |why: String| {
            format!(
                "error: {} {why}, for {num_docs} doc(s); refusing a tampered index",
                path.display()
            )
        };
        let want = num_docs as u64 * 8;
        let len = map.len() as u64;
        if len < want || !(len - want).is_multiple_of(16) {
            return Err(tampered(format!(
                "holds {len} byte(s), want {want} plus 16 per UTF-16 doc"
            )));
        }
        let word = |at: &[u8]| u64::from_le_bytes(at.try_into().expect("8 bytes"));
        let (pairs, _) = map[want as usize..].as_chunks::<16>();
        let utf16: Vec<(u64, u64)> = pairs
            .iter()
            .map(|p| (word(&p[..8]), word(&p[8..])))
            .collect();
        let ordered = utf16.windows(2).all(|w| w[0].0 < w[1].0);
        if !ordered || utf16.last().is_some_and(|&(id, _)| id >= num_docs as u64) {
            return Err(tampered(
                "lists UTF-16 docs out of order or range".to_string(),
            ));
        }
        Ok(Self {
            map: Some(map),
            utf16,
        })
    }

    /// The stamps of no doc: the files of a search that no index describes.
    pub fn none() -> Self {
        Self {
            map: None,
            utf16: Vec::new(),
        }
    }

    pub fn get(&self, doc: usize) -> i64 {
        let at = doc * 8;
        let map = self.map.as_deref().unwrap_or_default();
        i64::from_le_bytes(map[at..at + 8].try_into().expect("8-byte slot"))
    }

    /// Doc `doc`'s file length when it was decoded from UTF-16.
    fn utf16(&self, doc: usize) -> Option<u64> {
        let at = self
            .utf16
            .binary_search_by_key(&(doc as u64), |&(id, _)| id);
        at.ok().map(|at| self.utf16[at].1)
    }

    /// Whether `meta` still matches doc `doc` of recorded text length `len`.
    fn holds(&self, doc: usize, meta: &std::fs::Metadata, len: u64) -> bool {
        Stamp::of(meta)
            == Stamp {
                len: self.utf16(doc).unwrap_or(len),
                mtime_ns: self.get(doc),
            }
    }
}

/// Per-doc states, plus [`WARNED`] once a doc's exclusion was reported.
const FRESH: u8 = 0;
const STALE: u8 = 1;
const GONE: u8 = 2;
const IGNORED: u8 = 3;
const KIND: u8 = 3;
const WARNED: u8 = 4;

/// Docs above this are statted on the stats pool.
const PARALLEL_STAT_MIN: usize = 64;

/// What stats and reads learned about each doc.
struct Known {
    root: PathBuf,
    stamps: Stamps,
    /// Per doc, once one is not fresh: a clean load allocates nothing.
    state: OnceLock<Box<[AtomicU8]>>,
    /// Indexed docs.
    num_docs: usize,
    /// Docs not [`FRESH`].
    changed: AtomicUsize,
    /// Bumped on every change of kind, and of the added set.
    epoch: AtomicUsize,
    /// The index dir, canonical: never an added file.
    exclude: Option<PathBuf>,
    added: Mutex<added::Added>,
    recorded: Option<Arc<Recorded>>,
    /// The walk's rule, loaded on first use.
    rules: Mutex<Option<ignore::IncrementalIgnore>>,
    /// Ignore files the index did not record, seen by this load: the
    /// baseline keeps them, so later loads walk their dirs again. A set: a
    /// server finds the same ones again at each query that walks there.
    new_ignores: Mutex<std::collections::BTreeSet<String>>,
    /// Recorded ignore inputs seen moved by this load.
    moved_ignores: Mutex<std::collections::BTreeSet<String>>,
    /// Whether every doc was statted and every added file found.
    complete: AtomicBool,
    /// Whether the warning that ignore files changed was said: once.
    ignores_said: AtomicBool,
    /// Whether a server asks watchman again before each query: its
    /// warnings then speak of queries, not searches.
    each_query: bool,
    /// What this process already reported as left out: a server finds the
    /// same ones again at each query.
    left_out: Mutex<std::collections::HashSet<Diagnostic>>,
}

impl Known {
    /// The states, none until a doc is not fresh.
    fn marks(&self) -> &[AtomicU8] {
        self.state.get().map_or(&[], |state| &state[..])
    }

    fn kind(&self, id: usize) -> u8 {
        self.marks()
            .get(id)
            .map_or(FRESH, |s| s.load(Ordering::Acquire) & KIND)
    }

    fn set(&self, id: usize, kind: u8) {
        self.update(id, kind, true);
    }

    /// [`Self::set`] unless `id` is [`IGNORED`]: whether it applied.
    fn settle(&self, id: usize, kind: u8) -> bool {
        self.update(id, kind, false)
    }

    fn update(&self, id: usize, kind: u8, force: bool) -> bool {
        // A doc not marked is fresh, so nothing records that it is.
        if kind == FRESH && self.state.get().is_none() {
            return true;
        }
        let state = self
            .state
            .get_or_init(|| (0..self.num_docs).map(|_| AtomicU8::new(FRESH)).collect());
        let Ok(old) = state[id].try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
            (force || s & KIND != IGNORED).then_some(s & WARNED | kind)
        }) else {
            return false;
        };
        // `changed` moves before `epoch`: a reader that sees the new epoch
        // sees the new count.
        match (old & KIND == FRESH, kind == FRESH) {
            (true, false) => {
                self.changed.fetch_add(1, Ordering::AcqRel);
            }
            (false, true) => {
                self.changed.fetch_sub(1, Ordering::AcqRel);
            }
            _ => {}
        }
        if old & KIND != kind {
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        true
    }

    /// Mark `id` as reported; whether this is the first time. The doc is
    /// not fresh, so it has a state.
    fn warn(&self, id: usize) -> bool {
        self.marks()[id].fetch_or(WARNED, Ordering::AcqRel) & WARNED == 0
    }

    /// Mark `id` gone unless ignored; the first exclusion of a doc per
    /// process adds an entry to `out`.
    fn exclude(&self, id: usize, path: &Path, why: &str, out: &mut Vec<Diagnostic>) {
        let first = self.settle(id, GONE) && self.warn(id);
        if first {
            out.push(Diagnostic::Excluded {
                path: path.to_owned(),
                why: why.to_owned(),
            });
        }
    }

    /// Add `what` to `out` unless this process already reported it.
    fn left_out_once(&self, what: Diagnostic, out: &mut Vec<Diagnostic>) {
        let mut said = self.left_out.lock().unwrap_or_else(PoisonError::into_inner);
        if said.insert(what.clone()) {
            out.push(what);
        }
    }

    /// Add the directories a walk could not list to `out`, once each.
    fn left_out_unlisted(&self, unlisted: Vec<(PathBuf, String)>, out: &mut Vec<Diagnostic>) {
        for (dir, why) in unlisted {
            self.left_out_once(Diagnostic::Unlisted { dir, why }, out);
        }
    }

    /// Stat `id` against its stamp, an ignored doc only if `force`: why it
    /// is gone, if it is.
    fn stat(&self, id: usize, path: &str, lens: &EndTable, force: bool) -> Option<String> {
        let (kind, why) = match std::fs::metadata(self.root.join(path)) {
            // A damaged range stamps nothing: the doc is stale, and read whole.
            Ok(meta)
                if lens
                    .length(id)
                    .is_ok_and(|len| self.stamps.holds(id, &meta, len)) =>
            {
                (FRESH, None)
            }
            Ok(_) => (STALE, None),
            Err(e) => (
                GONE,
                Some(match e.kind() {
                    std::io::ErrorKind::NotFound => "is missing".to_string(),
                    _ => format!("cannot stat ({e})"),
                }),
            ),
        };
        if self.update(id, kind, force) {
            why
        } else {
            None
        }
    }

    /// Whether the walk's rule skips root-relative `rel`.
    fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        rules
            .get_or_insert_with(|| crate::walk::rules(&self.root))
            .matched(rel, is_dir)
            .is_ignore()
    }

    /// Reload the walk's rule at its next use.
    fn reload_rules(&self) {
        *self.rules.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Stat `ids` (ascending), ignored ones only if `force`, then report the
    /// gone ones in order, or once when over half the docs are.
    fn stat_ids<P: Paths>(
        &self,
        ids: &[usize],
        files: P,
        lens: &EndTable,
        force: bool,
        out: &mut Vec<Diagnostic>,
    ) -> Result<(), String> {
        let gone = parallel(ids, |&id| {
            files.path(id).map(|path| self.stat(id, path, lens, force))
        });
        let gone = gone.into_iter().collect::<Result<Vec<_>, _>>()?;
        let n = gone.iter().flatten().count();
        if n * 2 > self.num_docs {
            out.push(Diagnostic::MostlyGone {
                gone: n,
                files: self.num_docs,
                root: self.root.clone(),
            });
        }
        for (&id, why) in ids.iter().zip(gone) {
            match why {
                Some(_) if n * 2 > self.num_docs => {
                    self.warn(id);
                }
                Some(why) => self.exclude(id, &self.root.join(files.path(id)?), &why, out),
                None => {}
            }
        }
        Ok(())
    }

    fn stat_all(
        &self,
        files: Checked<'_>,
        lens: &EndTable,
        force: bool,
        out: &mut Vec<Diagnostic>,
    ) {
        let ids: Vec<usize> = (0..self.num_docs).collect();
        said(self.stat_ids(&ids, files, lens, force, out), out);
    }

    /// Take root-relative `paths` (any order) as all that may differ in
    /// ascending `files`, instead of the stat pass and discovery: the number
    /// kept, or None when they cost more than the stat pass (nothing is
    /// touched then: past [`journal::reported_cap`]). The paths are read
    /// from `files` as they are touched.
    ///
    /// A dir the index did not record, or a path under one, counts once, as
    /// the topmost such dir, which discovery walks: its added files become
    /// those the walk finds now. A hidden one is skipped. A doc that watchman
    /// reported is statted. A recorded dir that it reported, and the parent of
    /// any other path it reported that is not hidden, are listed again, one
    /// level: the docs in each are
    /// statted, a recorded subdir that moved is listed in turn, one that
    /// went has its docs statted, a new one is walked. Then the ignore
    /// inputs: those outside the tree and the other always-checked ones, and
    /// the ignore files that watchman reported. With nothing reported that
    /// is all a replay does.
    fn replay<P: Paths>(
        &self,
        recorded: &Arc<Recorded>,
        paths: &[String],
        files: P,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Option<usize>, String> {
        let root = &self.root;
        let tree = OnceLock::new();
        let tree = || tree.get_or_init(|| crate::walk::Root::open(root));
        let (mut ids, mut dirs, mut scopes, mut kept) = (Vec::new(), Vec::new(), Vec::new(), 0);
        let (mut reported_ignores, mut new_dirs) = (Vec::new(), std::collections::HashSet::new());
        let mut recorded_ignores = Vec::new();
        for rel in paths {
            let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
            if rel.is_empty() || self.excluded(root, rel) {
                continue;
            }
            if !recorded.is_dir(parent)? {
                let top = unrecorded(Some(recorded), rel)?;
                if !top.rsplit('/').next().is_some_and(|n| n.starts_with('.')) {
                    new_dirs.insert(top);
                }
                continue;
            }
            if let Some(id) = files.find(rel)? {
                ids.push(id);
            } else if recorded.is_dir(rel)? {
                dirs.push(rel.clone());
            } else if !name.starts_with('.') {
                if tree().dir(rel).is_some() {
                    new_dirs.insert(rel.as_str());
                    continue;
                }
                dirs.push(parent.to_owned());
            }
            kept += 1;
            if let Some(dir) = crate::walk::ignore_file_dir(rel) {
                scopes.push(dir.to_owned());
                if recorded.is_ignore(rel)? {
                    recorded_ignores.push(rel.clone());
                } else if tree().file(rel).is_some() {
                    reported_ignores.push(rel.clone());
                }
            }
        }
        let kept = kept + new_dirs.len();
        if kept > journal::reported_cap(files.len()) {
            return Ok(None);
        }
        self.keep_ignores(reported_ignores);
        scopes.extend(new_dirs.into_iter().map(str::to_owned));
        let seek = |key: &str| files.partition_point(0..files.len(), |f| f < key);
        let (mut listed, mut seen) = (Vec::new(), std::collections::HashSet::new());
        while let Some(dir) = dirs.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            ids.extend(direct(&dir, files.len(), |i| files.path(i), seek)?);
            for (child, stamp) in recorded.child_dirs(&dir)? {
                match tree().dir(child) {
                    Some(now) if now == stamp => {}
                    Some(_) => dirs.push(child.to_owned()),
                    _ => ids.extend(added::docs_under(files, child)?),
                }
            }
            listed.push(if dir.is_empty() {
                root.clone()
            } else {
                root.join(dir)
            });
        }
        ids.sort_unstable();
        ids.dedup();
        self.stat_ids(&ids, files, lens, false, left_out)?;
        let prune = Arc::clone(recorded);
        let walked = crate::walk::walk_changed(root, listed.clone(), self.exclude.as_deref(), {
            move |rel| prune.is_dir(rel).unwrap_or(false)
        });
        self.left_out_unlisted(walked.unlisted, left_out);
        self.add(&self.text_only(root, added::unlisted(walked.files, files)?, left_out));
        let moved = recorded.ignore_scopes(root, &listed, Some(&recorded_ignores))?;
        scopes.extend(self.apply_ignores(moved, left_out));
        self.discover_scopes(scopes, files, lens, left_out)?;
        self.complete.store(true, Ordering::Release);
        Ok(Some(kept))
    }

    /// Keep `found` (ignore files) for the baseline.
    fn keep_ignores(&self, found: Vec<String>) {
        let mut ignores = self
            .new_ignores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ignores.extend(found);
    }

    /// The dirs of `changes` to walk again. Keeps its new ignore files for
    /// the baseline, and warns when any ignore file moved or is new
    /// since the index: every load walks the dirs they govern again.
    fn apply_ignores(
        &self,
        changes: recorded::IgnoreScopes,
        out: &mut Vec<Diagnostic>,
    ) -> Vec<String> {
        self.keep_ignores(changes.found);
        self.keep_ignores(changes.kept);
        let new = self
            .new_ignores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut moved = (self.moved_ignores.lock()).unwrap_or_else(PoisonError::into_inner);
        moved.extend(changes.moved);
        let n = moved.union(&new).count();
        if n > 0 && !self.ignores_said.swap(true, Ordering::Relaxed) {
            out.push(Diagnostic::Check(ignores_changed(n, self.each_query)));
        }
        changes.scopes
    }

    /// [`Self::discover`] of the outermost of root-relative `scopes`.
    fn discover_scopes<P: Paths>(
        &self,
        scopes: Vec<String>,
        files: P,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<(), String> {
        let root = &self.root;
        for scope in outermost(scopes) {
            self.discover(root, &root.join(scope), files, lens, left_out)?;
        }
        Ok(())
    }
}

/// Add the refusal of a read of `files` to `out`: a [`Checked`] table has none.
fn said(read: Result<(), String>, out: &mut Vec<Diagnostic>) {
    if let Err(why) = read {
        out.push(Diagnostic::Check(why));
    }
}

/// `n` ignore files moved or are new since the index, which every load
/// applies by walking the dirs they govern again; worded for a server's
/// queries if `served`: the line.
fn ignores_changed(n: usize, served: bool) -> String {
    let (files, dirs) = match n {
        1 => ("file", "its directory"),
        _ => ("files", "their directories"),
    };
    let each = if served { "query" } else { "search" };
    format!(
        "{n} ignore {files} changed since the index; each {each} reads {dirs} again \
         (re-run index to make searches fast again)"
    )
}

/// Added file `rel`, or its topmost ancestor the walk did not record: a
/// replay walks that dir for any path under it.
fn unrecorded<'a>(recorded: Option<&Recorded>, rel: &'a str) -> Result<&'a str, String> {
    let Some(recorded) = recorded else {
        return Ok(rel);
    };
    for (i, _) in rel.match_indices('/') {
        if !recorded.is_dir(&rel[..i])? {
            return Ok(&rel[..i]);
        }
    }
    Ok(rel)
}

/// What a search re-checked instead of every file, as it notes it.
pub fn named(n: usize, kept: usize) -> String {
    format!("watchman and the baseline named {n} path(s), {kept} kept")
}

/// Under `--verbose`, a note in `out`: what a re-check took from watchman,
/// and its cost, the ask from `asked` to `applied` and the re-check since.
fn timed(
    what: std::fmt::Arguments<'_>,
    asked: std::time::Instant,
    applied: std::time::Instant,
    out: &mut Vec<Diagnostic>,
) {
    if crate::verbose::verbose() {
        let (ask, apply) = (applied - asked, applied.elapsed());
        out.push(Diagnostic::Note(format!(
            "{what} (ask {ask:.1?}, apply {apply:.1?})"
        )));
    }
}

/// `f` of each item, in order; on the stats pool above [`PARALLEL_STAT_MIN`] items.
fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    crate::pool::map(crate::pool::Kind::Stats, items, PARALLEL_STAT_MIN, f)
}

/// How a load's check learned what changed since the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Learned {
    /// The index holds the files: there is nothing to check.
    Stored,
    /// No ask was due (below 50,000 docs, or a server that does not
    /// watch): every file is checked.
    NotDue,
    /// Watchman and the baseline named `named` paths, and `kept` of them
    /// were re-checked instead of every file.
    Answered { named: usize, kept: usize },
    /// Watchman could not say, and the load warned why: every file is
    /// checked.
    Checked,
}

/// Docs a query treats apart from the index's answer, each ascending.
#[derive(Debug, Default, PartialEq)]
pub struct Snapshot {
    pub stale: Vec<usize>,
    pub gone: Vec<usize>,
    /// Live added docs: `num_docs + slot`.
    pub added: Vec<usize>,
    /// Every added slot's path.
    pub names: Arc<[String]>,
}

#[derive(Default)]
struct LastClock {
    token: Option<journal::Token>,
    refresh: bool,
}

/// The files source: root plus the recorded stamps, and what is known of
/// each doc since.
pub struct Files {
    known: Arc<Known>,
    /// The index a load asks watchman about, and keeps a record of.
    index: Option<journal::Index>,
    /// The last token taken, before its re-check: the next ask is since
    /// it, and [`Self::checkpoint`] saves it.
    last: Mutex<LastClock>,
    /// Whether the record was saved: once per process.
    saved: AtomicBool,
    /// The warning a server printed last, until watchman answers again.
    said: Mutex<Option<String>>,
    /// Why a server cannot use watchman at all, found at its start.
    refusal: Mutex<Option<String>>,
    /// Serializes re-checks, token saves, and updates from document reads.
    rechecking: Mutex<()>,
    /// Advances after a re-check, invalidating updates from older reads.
    checked: AtomicUsize,
}

impl Files {
    /// The tree the docs are read from.
    pub fn root(&self) -> &Path {
        &self.known.root
    }

    /// Checks the root only; no doc is statted here.
    pub fn open(root: PathBuf, stamps: Stamps, num_docs: usize) -> Result<Self, String> {
        if !root.is_dir() {
            return Err(format!(
                "error: corpus root {} is not a directory; move the tree back or re-run `fmgrep index`",
                root.display()
            ));
        }
        Ok(Self {
            known: Arc::new(Known {
                root,
                stamps,
                state: OnceLock::new(),
                num_docs,
                changed: AtomicUsize::new(0),
                epoch: AtomicUsize::new(0),
                exclude: None,
                added: Mutex::default(),
                recorded: None,
                rules: Mutex::default(),
                new_ignores: Mutex::default(),
                moved_ignores: Mutex::default(),
                complete: AtomicBool::new(false),
                ignores_said: AtomicBool::new(false),
                each_query: false,
                left_out: Mutex::default(),
            }),
            index: None,
            last: Mutex::default(),
            saved: AtomicBool::new(false),
            said: Mutex::default(),
            refusal: Mutex::default(),
            rechecking: Mutex::default(),
            checked: AtomicUsize::new(0),
        })
    }

    /// The files source of `rels` under `root` (each a text file found
    /// just now), and of no indexed doc: all of them are added files.
    pub fn listed(root: PathBuf, rels: &[String]) -> Result<Self, String> {
        let mut files = Self::open(root, Stamps::none(), 0)?;
        let known = Arc::get_mut(&mut files.known).expect("listed precedes sharing");
        known.add(rels);
        known.complete.store(true, Ordering::Release);
        Ok(files)
    }

    /// Let [`Self::replay`] ask watchman, for `index`; and
    /// [`Self::recheck`] too, before each query, if `each_query`. Before
    /// any watch or discovery.
    pub fn ask(&mut self, index: journal::Index, each_query: bool) {
        let known = Arc::get_mut(&mut self.known).expect("ask precedes sharing");
        known.each_query = each_query;
        self.index = Some(index);
    }

    /// The canonical root and the walk's record to ask with, or why not.
    fn askable(&self) -> Result<(PathBuf, &Arc<Recorded>), String> {
        let root = &self.known.root;
        let canonical = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve {} ({e})", root.display()))?;
        match &self.known.recorded {
            Some(recorded) => Ok((canonical, recorded)),
            None => Err("the index has no dirs.stamps; re-run index".to_owned()),
        }
    }

    /// Re-check what may differ (what watchman names, plus the saved
    /// baseline) instead of [`Self::stat_all`] and discovery, unless no
    /// ask is due (a server's always is), or, saying why on stderr, when
    /// watchman cannot say. A damaged row of the walk record is an error:
    /// the search stops, it does not check every file instead.
    pub fn replay(
        &self,
        files: &FileTable,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Learned, String> {
        let Some(index) = &self.index else {
            return Ok(Learned::NotDue);
        };
        if !self.known.each_query && !journal::due(files.len()) {
            return Ok(Learned::NotDue);
        }
        let _span = tracing::info_span!("watchman").entered();
        let (root, recorded) = match self.askable() {
            Ok(askable) => askable,
            Err(why) if self.known.each_query => {
                *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
                return Ok(Learned::Checked);
            }
            Err(why) => {
                left_out.push(Diagnostic::Check(journal::cannot(&why)));
                return Ok(Learned::Checked);
            }
        };
        let asked = std::time::Instant::now();
        let answer = journal::ask(&root, index, files.len(), self.known.each_query, left_out);
        if let Some(why) = answer.why {
            self.degraded(why);
        }
        if let Some(why) = answer.lasting {
            *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
        }
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = LastClock {
            token: answer.token,
            refresh: answer.refresh,
        };
        let Some(paths) = answer.paths else {
            return Ok(Learned::Checked);
        };
        let applied = std::time::Instant::now();
        let Some(kept) = self.known.replay(recorded, &paths, files, lens, left_out)? else {
            let over = journal::over(journal::reported_cap(files.len()));
            left_out.push(Diagnostic::Check(over));
            return Ok(Learned::Checked);
        };
        let n = paths.len();
        timed(format_args!("{}", named(n, kept)), asked, applied, left_out);
        Ok(Learned::Answered { named: n, kept })
    }

    /// Why a server cannot use watchman at all, as its start found: not
    /// installed, no daemon on `WATCHMAN_SOCK`, a network filesystem, an
    /// index without `dirs.stamps`, and the like. Watchman reading the
    /// tree, or late, is no such cause.
    pub fn refusal(&self) -> Option<String> {
        self.refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A server's start that took no token says why: its first query
    /// prints a warning only when the reason differs.
    fn degraded(&self, why: String) {
        if self.known.each_query {
            *self.said.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
        }
    }

    /// Before a served query: ask watchman what changed since the last
    /// token, then re-check those paths; when watchman cannot say, check
    /// every file as a new load would. On stderr, why every file was
    /// checked, each time the reason changes, and a note once watchman
    /// answers again. Whether it re-checked, or why a damaged stamps file
    /// stops the query.
    pub fn recheck(
        &self,
        files: Checked<'_>,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<bool, String> {
        if self.index.is_none() || !self.known.each_query {
            return Ok(false);
        }
        let _one = self
            .rechecking
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let result = self.recheck_locked(files, lens, left_out);
        self.checked.fetch_add(1, Ordering::Release);
        result
    }

    fn recheck_locked(
        &self,
        files: Checked<'_>,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<bool, String> {
        self.known.reload_rules();
        let why = match self.askable() {
            Ok((root, recorded)) => self.ask_again(&root, recorded, files, lens, left_out)?,
            Err(why) => Some(journal::cannot(&why)),
        };
        if why.is_some()
            && let Err(e) = self.check_all(files, lens, left_out)
        {
            // The token may have moved past paths no check applied.
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Default::default();
            return Err(e);
        }
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        match (&why, said.is_some()) {
            (Some(line), _) if said.as_ref() != Some(line) => {
                left_out.push(Diagnostic::Check(line.clone()));
            }
            (None, true) => left_out.push(Diagnostic::Note(journal::ANSWERS_AGAIN.to_owned())),
            _ => {}
        }
        *said = why;
        Ok(true)
    }

    /// Publish a read's changes only if no re-check happened during the read.
    /// The caller loads `checked` before doing I/O.
    fn update_from_read<T>(&self, checked: usize, update: impl FnOnce() -> T) -> Option<T> {
        if !self.known.each_query {
            return Some(update());
        }
        // A re-check under way makes the read's news old: drop it, never wait.
        let _one = match self.rechecking.try_lock() {
            Ok(one) => one,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        (self.checked.load(Ordering::Acquire) == checked).then(update)
    }

    /// The ask and re-check of [`Self::recheck`]: why every file must be
    /// checked, if it must. The last token stays when watchman is only
    /// late; it goes when its daemon is gone. A damaged stamps file is an
    /// error, and the token stays: every later query fails the same way.
    fn ask_again(
        &self,
        root: &Path,
        recorded: &Arc<Recorded>,
        files: Checked<'_>,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Option<String>, String> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = std::time::Instant::now();
        let again = journal::again(root, last.token.as_ref());
        let moves = again.token.is_some() || !again.keep;
        let Some(paths) = again.paths else {
            if moves {
                last.refresh |= again.token.is_some();
                last.token = again.token;
            }
            return Ok(again.why);
        };
        drop(last);
        let applied = std::time::Instant::now();
        // The token moves only once the paths it reported are applied. After
        // a damaged row the next query asks since the old token, is told the
        // same paths and fails the same way: no change is dropped.
        let replayed = self.known.replay(recorded, &paths, files, lens, left_out)?;
        if moves {
            self.last
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .token = again.token;
        }
        let Some(kept) = replayed else {
            return Ok(Some(journal::over_since(journal::reported_cap(
                files.len(),
            ))));
        };
        let n = paths.len();
        timed(
            format_args!("watchman reported {n} path(s) changed, {kept} kept"),
            asked,
            applied,
            left_out,
        );
        Ok(again.why)
    }

    /// What a new load finds: every doc statted, ignored ones too, then
    /// discovery, which marks again what the rules skip.
    fn check_all(
        &self,
        files: Checked<'_>,
        lens: &EndTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<(), String> {
        self.known.stat_all(files, lens, true, left_out);
        self.discover(files, lens, left_out)
    }

    /// Once every doc is known, save the last token and what differs now
    /// (the baseline) in the user's cache: once per process, so a server
    /// saves after its first query that has a token. The record's path,
    /// when this call wrote it.
    pub fn checkpoint(
        &self,
        files: &FileTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Option<PathBuf>, String> {
        let Some(index) = &self.index else {
            return Ok(None);
        };
        // Saved once: `saved` only goes from false to true, so a query
        // that finds it set need not queue behind the re-checks of the
        // queries that came after it.
        if self.saved.load(Ordering::Acquire) {
            return Ok(None);
        }
        let _one = self
            .rechecking
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.saved.load(Ordering::Acquire) || !self.known.complete.load(Ordering::Acquire) {
            return Ok(None);
        }
        let (token, refresh) = {
            let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
            (last.token.clone(), last.refresh)
        };
        let (Some(token), Ok(root)) = (token, self.known.root.canonicalize()) else {
            return Ok(None);
        };
        self.saved.store(true, Ordering::Release);
        let snap = self.snapshot();
        let mut baseline = Vec::new();
        for &id in snap.stale.iter().chain(&snap.gone) {
            baseline.extend(files.path(id)?.map(str::to_owned));
        }
        let recorded = self.known.recorded.as_deref();
        for &doc in &snap.added {
            baseline.push(unrecorded(recorded, &snap.names[doc - files.len()])?.to_owned());
        }
        let ignores = self.known.new_ignores.lock();
        baseline.extend(
            ignores
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        baseline.sort_unstable();
        baseline.dedup();
        let cap = journal::reported_cap(files.len());
        match journal::save(&root, index, token, baseline, cap, refresh) {
            Ok(path) => Ok(Some(path)),
            Err(line) => {
                left_out.push(Diagnostic::Check(line));
                Ok(None)
            }
        }
    }

    /// Never take `index_dir` for an added file. Before any watch or
    /// discovery.
    pub fn exclude(&mut self, index_dir: &Path) {
        let known = Arc::get_mut(&mut self.known).expect("exclude precedes sharing");
        known.exclude = index_dir.canonicalize().ok();
    }

    /// Discover added files from what `index` recorded, not a full walk.
    /// Before any watch or discovery.
    pub fn record(&mut self, recorded: Recorded) {
        let known = Arc::get_mut(&mut self.known).expect("record precedes sharing");
        known.recorded = Some(Arc::new(recorded));
    }

    /// Stat every doc; each newly gone one adds an entry, in doc order.
    pub fn stat_all(&self, files: Checked<'_>, lens: &EndTable, left_out: &mut Vec<Diagnostic>) {
        let _span = tracing::info_span!("stat").entered();
        self.known.stat_all(files, lens, false, left_out);
    }

    /// The ignore files seen moved or new since the index, ascending;
    /// `None` when the index recorded no walk.
    pub fn ignores(&self) -> Option<Vec<String>> {
        let known = &*self.known;
        known.recorded.as_ref()?;
        let names = |set: &Mutex<std::collections::BTreeSet<String>>| {
            set.lock().unwrap_or_else(PoisonError::into_inner).clone()
        };
        let mut all = names(&known.moved_ignores);
        all.extend(names(&known.new_ignores));
        Some(all.into_iter().collect())
    }

    /// Whether any doc is stale or gone.
    pub fn changed(&self) -> bool {
        self.known.changed.load(Ordering::Acquire) > 0
    }

    /// A count that moves whenever a doc changes kind.
    pub fn epoch(&self) -> usize {
        self.known.epoch.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut snap = Snapshot::default();
        let num_docs = self.known.num_docs;
        if self.changed() {
            for id in 0..num_docs {
                match self.known.kind(id) {
                    STALE => snap.stale.push(id),
                    GONE | IGNORED => snap.gone.push(id),
                    _ => {}
                }
            }
        }
        let mut added = self.known.added();
        snap.added = added.live().map(|slot| num_docs + slot).collect();
        snap.names = added.names();
        snap
    }

    /// Doc `doc`'s current text: `buf()` (its recorded `len`) filled while
    /// the stamp holds and the doc is not UTF-16, else
    /// [`crate::binary::text`] of the whole file, and the doc turns stale
    /// unless it is the indexed UTF-16 text. A file that is ignored, cannot
    /// be read or is no longer text is excluded: `None`.
    pub fn read(
        &self,
        doc: usize,
        rel: &str,
        len: usize,
        buf: impl FnOnce() -> Vec<u8>,
        left_out: &mut Vec<Diagnostic>,
    ) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let known = &*self.known;
        let checked = self.checked.load(Ordering::Acquire);
        if known.kind(doc) == IGNORED {
            return None;
        }
        let path = known.root.join(rel);
        let exclude = |why: &str, out: &mut Vec<Diagnostic>| {
            self.update_from_read(checked, || known.exclude(doc, &path, why, out));
        };
        let failed = |e: std::io::Error, out: &mut Vec<Diagnostic>| {
            exclude(&format!("cannot read ({e})"), out);
            None
        };
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => return failed(e, left_out),
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(e) => return failed(e, left_out),
        };
        let holds = known.stamps.holds(doc, &meta, len as u64);
        if holds && known.stamps.utf16(doc).is_none() {
            let mut buf = buf();
            return match file.read_exact(&mut buf) {
                Ok(()) => Some(buf),
                Err(e) => failed(e, left_out),
            };
        }
        let stale = || {
            self.update_from_read(checked, || known.settle(doc, STALE))
                .unwrap_or_else(|| known.kind(doc) != IGNORED)
        };
        if !holds && !stale() {
            return None;
        }
        if meta.len() > crate::binary::MAX_DOC_BYTES {
            exclude(&crate::binary::Skip::TooLarge.to_string(), left_out);
            return None;
        }
        let mut whole = Vec::with_capacity(meta.len().try_into().unwrap_or(0));
        if let Err(e) = file.read_to_end(&mut whole) {
            return failed(e, left_out);
        }
        match crate::binary::text(whole) {
            Ok(text) => {
                if holds && text.bytes.len() != len {
                    stale();
                }
                Some(text.bytes)
            }
            Err(why) => {
                exclude(&why.to_string(), left_out);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_keeps_item_order_and_runs_each_item_once() {
        for len in [0, PARALLEL_STAT_MIN, PARALLEL_STAT_MIN + 1, 1000] {
            let items: Vec<usize> = (0..len).collect();
            let runs = AtomicUsize::new(0);
            let got = parallel(&items, |&i| {
                runs.fetch_add(1, Ordering::Relaxed);
                i * 3
            });
            assert_eq!(
                got,
                items.iter().map(|i| i * 3).collect::<Vec<_>>(),
                "len={len}"
            );
            assert_eq!(runs.into_inner(), len, "len={len}");
        }
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn a_parallel_panic_resumes_on_the_caller() {
        let items: Vec<usize> = (0..100).collect();
        parallel(&items, |&i| assert!(i != 42, "boom"));
    }

    #[test]
    fn stamps_round_trip_and_size_skew_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        write_stamps(tmp.path(), &[1, -2, i64::MAX], &[]).unwrap();
        let stamps = Stamps::open(tmp.path(), 3).unwrap();
        assert_eq!(
            [stamps.get(0), stamps.get(1), stamps.get(2)],
            [1, -2, i64::MAX]
        );
        assert_eq!(stamps.utf16(1), None);
        let Err(err) = Stamps::open(tmp.path(), 2) else {
            panic!("a skewed docs.stamps must be refused");
        };
        assert!(
            err.contains(DOCS_STAMPS) && err.contains("tampered"),
            "got: {err}"
        );
        write_stamps(tmp.path(), &[1, -2, i64::MAX], &[(0, 7), (2, 9)]).unwrap();
        let stamps = Stamps::open(tmp.path(), 3).unwrap();
        assert_eq!(stamps.get(2), i64::MAX);
        let utf16: Vec<_> = (0..3).map(|doc| stamps.utf16(doc)).collect();
        assert_eq!(utf16, [Some(7), None, Some(9)]);
        assert!(Stamps::open(tmp.path(), 4).is_err(), "8 bytes short");
    }

    #[test]
    fn stamps_refuse_unordered_or_out_of_range_utf16_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        for pairs in [&[(1, 5), (1, 5)][..], &[(2, 5), (1, 5)], &[(3, 5)]] {
            write_stamps(tmp.path(), &[0, 0, 0], pairs).unwrap();
            let Err(err) = Stamps::open(tmp.path(), 3) else {
                panic!("{pairs:?} must be refused");
            };
            assert!(err.contains("tampered"), "got: {err}");
        }
    }

    /// One file per doc under `<dir>/corpus`, stamped into `<dir>`.
    pub(super) struct Fix {
        pub(super) path: PathBuf,
        index: PathBuf,
        pub(super) files: FileTable,
        pub(super) lens: EndTable,
    }

    impl Fix {
        /// The paths of `files`, checked.
        pub(super) fn paths(&self) -> Checked<'_> {
            self.files.checked().unwrap()
        }
    }

    pub(super) fn stage_files(dir: &Path, docs: &[&[u8]]) -> Fix {
        let path = dir.join("corpus");
        std::fs::create_dir_all(&path).unwrap();
        let files: FileTable = (0..docs.len()).map(|i| format!("d{i:04}.c")).collect();
        let mut mtimes = Vec::new();
        for (name, d) in files.checked().unwrap().iter().zip(docs) {
            std::fs::write(path.join(name), d).unwrap();
            mtimes.push(Stamp::of(&std::fs::metadata(path.join(name)).unwrap()).mtime_ns);
        }
        write_stamps(dir, &mtimes, &[]).unwrap();
        Fix {
            path,
            index: dir.to_path_buf(),
            files,
            lens: EndTable::from_lengths(docs.iter().map(|d| d.len() as u64)).unwrap(),
        }
    }

    pub(super) fn open_files(fix: &Fix) -> Files {
        let stamps = Stamps::open(&fix.index, fix.lens.len()).unwrap();
        Files::open(fix.path.clone(), stamps, fix.lens.len()).unwrap()
    }

    impl Files {
        fn kinds(&self) -> Vec<u8> {
            (0..self.known.num_docs)
                .map(|id| self.known.kind(id))
                .collect()
        }

        fn warned(&self, id: usize) -> bool {
            self.known.marks()[id].load(Ordering::Acquire) & WARNED != 0
        }
    }

    fn stale_gone(files: &Files) -> (Vec<usize>, Vec<usize>) {
        let snap = files.snapshot();
        (snap.stale, snap.gone)
    }

    #[test]
    fn stat_all_finds_stale_and_gone_and_warns_once() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"printk", b"zz", b"printk zz"]);
        std::fs::write(fix.path.join(&fix.paths()[1]), b"zzzz").unwrap();
        std::fs::remove_file(fix.path.join(&fix.paths()[2])).unwrap();
        let files = open_files(&fix);
        assert!(!files.changed(), "nothing is statted at open");
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert_eq!(files.kinds(), [FRESH, STALE, GONE]);
        assert_eq!(stale_gone(&files), (vec![1], vec![2]));
        assert!(files.changed() && files.warned(2) && !files.warned(1));
    }

    #[test]
    fn a_clean_stat_pass_allocates_no_state_and_the_first_change_allocates_it() {
        let tmp = tempfile::tempdir().unwrap();
        let docs: Vec<Vec<u8>> = (0..200).map(|i| format!("doc {i}").into_bytes()).collect();
        let fix = stage_files(
            tmp.path(),
            &docs.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        );
        let files = open_files(&fix);
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert!(!files.changed() && files.known.state.get().is_none());
        assert_eq!(files.kinds(), vec![FRESH; 200]);
        assert!(files.snapshot().stale.is_empty());
        std::fs::remove_file(fix.path.join(&fix.paths()[9])).unwrap();
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert_eq!(files.known.state.get().map(|s| s.len()), Some(200));
        assert_eq!(stale_gone(&files), (vec![], vec![9]));
    }

    #[test]
    fn stat_pass_tracks_fresh_stale_gone_transitions() {
        let tmp = tempfile::tempdir().unwrap();
        let many: Vec<Vec<u8>> = (0..200).map(|i| format!("doc {i}").into_bytes()).collect();
        let docs: Vec<&[u8]> = many.iter().map(Vec::as_slice).collect();
        let fix = stage_files(tmp.path(), &docs);
        let files = open_files(&fix);
        let path = |id: usize| fix.path.join(&fix.paths()[id]);
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert!(!files.changed());
        std::fs::write(path(150), b"changed!!").unwrap();
        std::fs::remove_file(path(7)).unwrap();
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert_eq!(stale_gone(&files), (vec![150], vec![7]));
        // A reappearing file is stale; one matching its stamp again is fresh.
        std::fs::write(path(7), b"back").unwrap();
        let old = std::fs::File::options()
            .write(true)
            .open(path(150))
            .unwrap();
        old.set_len(0).unwrap();
        std::io::Write::write_all(&mut &old, &many[150]).unwrap();
        old.set_modified(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_nanos(files.known.stamps.get(150) as u64),
        )
        .unwrap();
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert_eq!(stale_gone(&files), (vec![7], vec![]));
        assert_eq!(files.known.changed.load(Ordering::Acquire), 1);
    }

    #[test]
    fn read_turns_a_changed_doc_stale_and_an_unreadable_one_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"printk", b"zz", b"aa"]);
        let files = open_files(&fix);
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        std::fs::write(fix.path.join(&fix.paths()[1]), b"zz grew").unwrap();
        std::fs::write(fix.path.join(&fix.paths()[2]), b"a\0binary").unwrap();
        let read = |id: usize| {
            let len = fix.lens.length(id).unwrap() as usize;
            files.read(id, &fix.paths()[id], len, || vec![0; len], &mut Vec::new())
        };
        assert_eq!(read(0).as_deref(), Some(&b"printk"[..]));
        assert_eq!(read(1).as_deref(), Some(&b"zz grew"[..]));
        assert_eq!(read(2), None);
        std::fs::remove_file(fix.path.join(&fix.paths()[0])).unwrap();
        assert_eq!(read(0), None);
        assert_eq!(files.kinds(), [GONE, STALE, GONE]);
        assert!(files.warned(0) && files.warned(2));
    }

    #[test]
    fn a_read_started_before_a_recheck_cannot_hide_a_restored_doc() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"printk", b"zz"]);
        let mut files = open_files(&fix);
        files.ask(
            Index {
                dir: fix.index.clone(),
                started_ns: 0,
            },
            true,
        );
        let path = fix.path.join(&fix.paths()[0]);
        std::fs::remove_file(&path).unwrap();
        let checked = files.checked.load(Ordering::Acquire);
        let why = std::fs::File::open(&path).unwrap_err().to_string();

        std::fs::write(&path, b"restored printk").unwrap();
        let mut found = Vec::new();
        assert!(files.recheck(fix.paths(), &fix.lens, &mut found).unwrap());
        assert_eq!(files.kinds(), [STALE, FRESH]);
        files.update_from_read(checked, || files.known.exclude(0, &path, &why, &mut found));
        assert_eq!(stale_gone(&files), (vec![0], vec![]));
    }

    /// Once the record is saved, a query's checkpoint returns at once: it
    /// does not wait for a re-check that another query holds the lock for.
    #[test]
    fn a_checkpoint_after_the_save_does_not_wait_for_a_recheck() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"printk", b"zz"]);
        let mut files = open_files(&fix);
        files.ask(
            Index {
                dir: fix.index.clone(),
                started_ns: 0,
            },
            true,
        );
        files.saved.store(true, Ordering::Release);
        let files = &files;
        let held = files.rechecking.lock().unwrap();
        std::thread::scope(|scope| {
            let done = scope.spawn(move || files.checkpoint(&fix.files, &mut Vec::new()));
            let start = std::time::Instant::now();
            while !done.is_finished() && start.elapsed() < std::time::Duration::from_secs(5) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let returned = done.is_finished();
            drop(held);
            assert_eq!(done.join().unwrap().unwrap(), None);
            assert!(returned, "the checkpoint queued behind the held lock");
        });
    }

    #[test]
    fn an_ignored_doc_survives_the_stat_pass_and_is_never_warned() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"printk", b"zz", b"aa"]);
        let files = open_files(&fix);
        files.known.set(1, IGNORED);
        files.known.set(2, IGNORED);
        std::fs::write(fix.path.join(&fix.paths()[1]), b"zz changed").unwrap();
        std::fs::remove_file(fix.path.join(&fix.paths()[2])).unwrap();
        files.stat_all(fix.paths(), &fix.lens, &mut Vec::new());
        assert_eq!(files.kinds(), [FRESH, IGNORED, IGNORED]);
        assert_eq!(stale_gone(&files), (vec![], vec![1, 2]));
        assert_eq!(
            files.read(1, &fix.paths()[1], 2, || vec![0; 2], &mut Vec::new()),
            None
        );
        assert!(!files.warned(1) && !files.warned(2));
    }

    /// `docs` and a binary `kb/k.bin` under `<dir>/corpus`, backdated and
    /// recorded as `index` records them.
    #[cfg(unix)]
    fn stage_reported(dir: &Path, docs: &[&str]) -> Fix {
        stage_with_ignores(dir, docs, &[], &[])
    }

    /// [`stage_reported`] with the `ignores` files besides, each `"x\n"`, and
    /// the `racy` ones of them written just before the index began.
    #[cfg(unix)]
    fn stage_with_ignores(dir: &Path, docs: &[&str], ignores: &[&str], racy: &[&str]) -> Fix {
        let path = dir.join("corpus");
        for rel in docs.iter().chain(&["kb/k.bin"]).chain(ignores) {
            std::fs::create_dir_all(path.join(rel).parent().unwrap()).unwrap();
            let bytes = if rel.ends_with(".bin") {
                &b"\0\n"[..]
            } else {
                b"x\n"
            };
            std::fs::write(path.join(rel), bytes).unwrap();
        }
        crate::tests::support::backdate(&path);
        for rel in racy {
            crate::testing::set_mtime(&path.join(rel), std::time::SystemTime::now());
        }
        write_stamps(dir, &vec![0; docs.len()], &[]).unwrap();
        let walk = crate::for_each_index_doc(&path, None, |_, _, _, _| Ok(())).unwrap();
        write_walk(dir, &path, &walk, std::time::SystemTime::now()).unwrap();
        Fix {
            path,
            index: dir.to_path_buf(),
            files: docs.iter().map(|d| d.to_string()).collect(),
            lens: EndTable::from_lengths(vec![2; docs.len()]).unwrap(),
        }
    }

    /// What a replay of `reported` finds of the ignore files: the kinds of
    /// the docs, the ignore files it names and what it said.
    #[cfg(unix)]
    fn after_replay(fix: &Fix, reported: &[&str]) -> (Files, Vec<Diagnostic>) {
        let mut files = open_files(fix);
        files.record(Recorded::open(&fix.index).unwrap().unwrap());
        let recorded = files.known.recorded.clone().unwrap();
        let reported: Vec<String> = reported.iter().map(|n| n.to_string()).collect();
        let mut said = Vec::new();
        let kept = files
            .known
            .replay(&recorded, &reported, fix.paths(), &fix.lens, &mut said);
        assert!(kept.unwrap().is_some());
        (files, said)
    }

    /// A replay of nothing stats the ignore files outside the tree and
    /// the other always-checked ones, and no other: an edit to one in the
    /// tree is seen once watchman reports it, and kept until it is undone.
    #[cfg(unix)]
    #[test]
    fn a_clean_replay_stats_only_the_ignore_files_outside_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let docs = ["a.c", "sub/x.c", "z.c"];
        let fix = stage_with_ignores(tmp.path(), &docs, &["sub/.ignore"], &[]);
        let at = |rel: &str| fix.path.join(rel);
        let say = |said: &[Diagnostic]| {
            said.iter()
                .filter(|d| matches!(d, Diagnostic::Check(_)))
                .count()
        };
        let (files, said) = after_replay(&fix, &[]);
        assert_eq!(files.kinds(), [FRESH; 3]);
        assert_eq!((files.ignores(), say(&said)), (Some(vec![]), 0));
        // In the tree: not seen, until it is reported.
        std::fs::write(at("sub/.ignore"), b"x.c\n").unwrap();
        let (files, said) = after_replay(&fix, &[]);
        assert_eq!(
            (files.kinds(), files.ignores()),
            (vec![FRESH; 3], Some(vec![]))
        );
        assert_eq!(say(&said), 0);
        let (files, said) = after_replay(&fix, &["sub/.ignore"]);
        assert_eq!(files.kinds(), [FRESH, IGNORED, FRESH]);
        let kept = vec!["sub/.ignore".to_owned()];
        assert_eq!(files.ignores(), Some(kept.clone()));
        let baseline = files.known.new_ignores.lock().unwrap().clone();
        assert_eq!(
            baseline.into_iter().collect::<Vec<_>>(),
            kept,
            "kept for the baseline"
        );
        assert_eq!(say(&said), 1, "one warning");
        // Undone: the stamp is the recorded one, and nothing is kept.
        std::fs::write(at("sub/.ignore"), b"x\n").unwrap();
        crate::testing::set_mtime(&at("sub/.ignore"), crate::testing::T0);
        let (files, said) = after_replay(&fix, &["sub/.ignore"]);
        assert_eq!(
            (files.kinds(), files.ignores()),
            (vec![FRESH; 3], Some(vec![]))
        );
        assert_eq!(say(&said), 0);
        // Outside the tree: seen at once, reported or not.
        std::fs::write(tmp.path().join(".ignore"), b"z.c\n").unwrap();
        let (files, _) = after_replay(&fix, &[]);
        assert_eq!(files.kinds(), [FRESH, FRESH, IGNORED]);
        assert_eq!(files.ignores(), Some(vec!["../.ignore".to_owned()]));
        std::fs::remove_file(tmp.path().join(".ignore")).unwrap();
        // The root's own `.git/info/exclude`, hidden from watchman.
        std::fs::create_dir_all(at(".git/info")).unwrap();
        std::fs::write(at(".git/info/exclude"), b"a.c\n").unwrap();
        let (files, _) = after_replay(&fix, &[]);
        assert_eq!(files.kinds(), [IGNORED, FRESH, FRESH]);
        assert_eq!(files.ignores(), Some(vec![".git/info/exclude".to_owned()]));
    }

    /// A recorded ignore file that moved and that a report names is both
    /// moved and kept: the warning counts it once.
    #[cfg(unix)]
    #[test]
    fn an_ignore_file_both_moved_and_kept_is_counted_once() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_with_ignores(tmp.path(), &["a.c", "sub/x.c"], &["sub/.ignore"], &[]);
        std::fs::write(fix.path.join("sub/.ignore"), b"x.c\n").unwrap();
        let (_, said) = after_replay(&fix, &["sub/.ignore"]);
        let checks: Vec<&str> = said
            .iter()
            .filter_map(|d| match d {
                Diagnostic::Check(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(checks, [ignores_changed(1, false)]);
    }

    /// A replay past the cap touches nothing, and keeps no new ignore file
    /// either: the stat pass that follows finds it.
    #[cfg(unix)]
    #[test]
    fn a_replay_past_the_cap_keeps_no_ignore_file() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c", "sub/x.c"]);
        std::fs::write(fix.path.join("sub/.ignore"), b"x.c\n").unwrap();
        let mut reported: Vec<String> = (0..65).map(|i| format!("n{i}.c")).collect();
        reported.push("sub/.ignore".to_owned());
        let reported: Vec<&str> = reported.iter().map(String::as_str).collect();
        let (files, kept) = replayed(&fix, &reported);
        assert_eq!(kept, Ok(None), "past 64, the cap of a small tree");
        assert!(files.known.new_ignores.lock().unwrap().is_empty());
    }

    /// An ignore file written within 2 s of the index is walked again at
    /// every load, and is not reported as changed.
    #[cfg(unix)]
    #[test]
    fn a_racy_ignore_file_is_walked_again_without_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let docs = ["a.c", "sub/x.c"];
        let fix = stage_with_ignores(tmp.path(), &docs, &["sub/.ignore"], &["sub/.ignore"]);
        std::fs::write(fix.path.join("sub/new.c"), b"x\n").unwrap();
        let (files, said) = after_replay(&fix, &[]);
        let names = files.snapshot().names;
        assert_eq!(
            &names[..],
            ["sub/new.c"],
            "the racy file's directory is walked"
        );
        assert_eq!(files.ignores(), Some(vec![]));
        assert!(
            !said.iter().any(|d| matches!(d, Diagnostic::Check(_))),
            "{said:?}"
        );
    }

    /// A replay reads the paths it touches, not the table: with the last path
    /// not UTF-8, naming the first is answered, naming the last is refused.
    #[cfg(unix)]
    #[test]
    fn a_replay_reads_only_the_paths_it_touches() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c", "b.c", "z.c"]);
        let table = crate::manifest::damaged(&[3, 6, 9], b"a.cb.c\xFF.c");
        let replay = |table: &FileTable, reported: &[&str]| {
            let mut files = open_files(&fix);
            files.record(Recorded::open(&fix.index).unwrap().unwrap());
            let recorded = files.known.recorded.clone().unwrap();
            let reported: Vec<String> = reported.iter().map(|n| n.to_string()).collect();
            let got = files
                .known
                .replay(&recorded, &reported, table, &fix.lens, &mut Vec::new());
            (files, got)
        };
        std::fs::remove_file(fix.path.join("a.c")).unwrap();
        let (files, got) = replay(&table, &["a.c"]);
        assert_eq!(got, Ok(Some(1)));
        assert_eq!(files.kinds(), [GONE, FRESH, FRESH]);
        let all_damaged = crate::manifest::damaged(&[1, 2, 3], b"\xFF\xFF\xFF");
        let (files, got) = replay(&all_damaged, &[]);
        assert_eq!(got, Ok(Some(0)), "nothing reported reads no path");
        assert!(files.known.state.get().is_none());
        let (_, got) = replay(&table, &["z.c"]);
        let err = got.unwrap_err();
        assert!(err.contains("not UTF-8") && err.contains("re-run"), "{err}");
        assert!(table.checked().is_err());
    }

    /// `fix`'s files with its record, after a replay of `reported`.
    #[cfg(unix)]
    fn replayed(fix: &Fix, reported: &[&str]) -> (Files, Result<Option<usize>, String>) {
        let mut files = open_files(fix);
        let recorded = Arc::new(Recorded::open(&fix.index).unwrap().unwrap());
        files.record(Recorded::open(&fix.index).unwrap().unwrap());
        let reported: Vec<String> = reported.iter().map(|n| n.to_string()).collect();
        let kept = files.known.replay(
            &recorded,
            &reported,
            fix.paths(),
            &fix.lens,
            &mut Vec::new(),
        );
        (files, kept)
    }

    #[cfg(unix)]
    #[test]
    fn replay_rechecks_what_is_reported_and_lists_reported_dirs_one_level() {
        let tmp = tempfile::tempdir().unwrap();
        let docs = ["a.c", "d/in/i.c", "d/m.c", "d/x.c", "keep/k.c", "z.c"];
        let fix = stage_reported(tmp.path(), &docs);
        let at = |rel: &str| fix.path.join(rel);
        let added = |f: &Files| {
            let s = f.snapshot();
            let n = fix.files.len();
            s.added
                .iter()
                .map(|&d| s.names[d - n].clone())
                .collect::<Vec<_>>()
        };
        std::fs::write(at("a.c"), b"xy\n").unwrap();
        // Same size, mtime restored: the stamp holds, so it stays fresh.
        std::fs::write(at("z.c"), b"y\n").unwrap();
        crate::tests::support::set_mtime(&at("z.c"), crate::tests::support::T0);
        std::fs::remove_file(at("d/x.c")).unwrap();
        std::fs::rename(at("d/in"), at("d/out")).unwrap();
        std::fs::write(at("kb/k.bin"), b"now text\n").unwrap();
        std::fs::remove_file(at("keep/k.c")).unwrap();
        let reported = ["a.c", "z.c", "d", "kb/k.bin", "gone/dir/x.c", ".hidden"];
        let (files, kept) = replayed(&fix, &reported);
        assert_eq!(
            kept,
            Ok(Some(6)),
            "a path under an unrecorded dir counts as that dir"
        );
        let want = [STALE, GONE, FRESH, GONE, FRESH, FRESH];
        assert_eq!(files.kinds(), want, "keep/k.c is not reported, nor its dir");
        assert_eq!(added(&files), ["d/out/i.c", "kb/k.bin"]);
        // A new file in the root: the root is listed, then each recorded
        // dir in it whose stamp moved.
        std::fs::write(at("top.c"), b"x\n").unwrap();
        let (files, kept) = replayed(&fix, &["top.c"]);
        assert_eq!(kept, Ok(Some(1)));
        assert_eq!(files.kinds(), [STALE, GONE, FRESH, GONE, GONE, FRESH]);
        assert_eq!(added(&files), ["d/out/i.c", "top.c"], "kb did not move");
        let many: Vec<String> = (0..65).map(|i| format!("n{i}.c")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let (files, kept) = replayed(&fix, &many);
        assert_eq!(kept, Ok(None), "past 64, the cap of a small tree");
        assert!(!files.changed(), "past the cap nothing is touched");
    }

    /// One set of marks across replays, as a server keeps: a path deep in
    /// a new dir walks that dir, and an ignore file made in it later drops
    /// the files it hides.
    #[cfg(unix)]
    #[test]
    fn replay_walks_a_new_dir_and_drops_what_its_ignore_file_hides() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c"]);
        let (files, _) = replayed(&fix, &[]);
        let recorded = Arc::new(Recorded::open(&fix.index).unwrap().unwrap());
        let replay = |reported: &[&str]| {
            let reported: Vec<String> = reported.iter().map(|n| n.to_string()).collect();
            files.known.replay(
                &recorded,
                &reported,
                fix.paths(),
                &fix.lens,
                &mut Vec::new(),
            )
        };
        let put = |rel: &str| {
            std::fs::create_dir_all(fix.path.join(rel).parent().unwrap()).unwrap();
            std::fs::write(fix.path.join(rel), b"x\n").unwrap();
        };
        put("e/x.c");
        put("e/sub/y.c");
        put(".h/z.c");
        assert_eq!(
            replay(&["e/sub/y.c", "e/sub", ".h/z.c"]),
            Ok(Some(1)),
            "e, once"
        );
        assert_eq!(added_paths(&files, &fix), ["e/sub/y.c", "e/x.c"]);
        std::fs::write(fix.path.join("e/.ignore"), b"x.c\n").unwrap();
        assert_eq!(replay(&["e/.ignore"]), Ok(Some(1)));
        assert_eq!(
            added_paths(&files, &fix),
            ["e/sub/y.c"],
            "e/x.c is ignored now"
        );
        std::fs::remove_file(fix.path.join("e/.ignore")).unwrap();
        assert_eq!(replay(&["e"]), Ok(Some(1)), "a new dir itself");
        assert_eq!(added_paths(&files, &fix), ["e/sub/y.c", "e/x.c"]);
    }

    /// A server's stat pass on marks it keeps finds what a new load finds:
    /// a doc that a new ignore file hid comes back once the file goes.
    #[cfg(unix)]
    #[test]
    fn checking_every_file_again_brings_back_a_doc_no_longer_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c", "sub/b.c"]);
        let (files, _) = replayed(&fix, &[]);
        files
            .check_all(fix.paths(), &fix.lens, &mut Vec::new())
            .unwrap();
        assert_eq!(files.kinds(), [FRESH, FRESH]);
        std::fs::write(fix.path.join("sub/.ignore"), b"b.c\n").unwrap();
        files
            .check_all(fix.paths(), &fix.lens, &mut Vec::new())
            .unwrap();
        assert_eq!(files.kinds(), [FRESH, IGNORED]);
        std::fs::remove_file(fix.path.join("sub/.ignore")).unwrap();
        files
            .check_all(fix.paths(), &fix.lens, &mut Vec::new())
            .unwrap();
        assert_eq!(files.kinds(), [FRESH, FRESH], "as a new load finds it");
        assert!(!files.warned(1));
    }

    /// The live added paths, by slot.
    fn added_paths(files: &Files, fix: &Fix) -> Vec<String> {
        let s = files.snapshot();
        let n = fix.files.len();
        s.added.iter().map(|&d| s.names[d - n].clone()).collect()
    }

    #[test]
    fn an_added_file_is_entered_as_its_topmost_unrecorded_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_files(tmp.path(), &[b"a"]);
        std::fs::create_dir_all(fix.path.join("old")).unwrap();
        let walk = crate::for_each_index_doc(&fix.path, None, |_, _, _, _| Ok(())).unwrap();
        write_walk(&fix.index, &fix.path, &walk, std::time::SystemTime::now()).unwrap();
        let recorded = Recorded::open(&fix.index).unwrap().unwrap();
        let r = Some(&recorded);
        assert_eq!(unrecorded(r, "n.c"), Ok("n.c"));
        assert_eq!(unrecorded(r, "old/n.c"), Ok("old/n.c"));
        assert_eq!(unrecorded(r, "new/sub/n.c"), Ok("new"));
        assert_eq!(unrecorded(r, "old/new/n.c"), Ok("old/new"));
        assert_eq!(unrecorded(None, "new/sub/n.c"), Ok("new/sub/n.c"));
    }

    /// An ignore file that is a symlink is checked at every load: watchman
    /// does not report an edit of its target.
    #[cfg(unix)]
    #[test]
    fn a_linked_ignore_file_is_checked_unreported() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c", "sub/x.c"]);
        let rules = tmp.path().join("rules");
        std::fs::write(&rules, b"other\n").unwrap();
        crate::testing::set_mtime(&rules, crate::testing::T0);
        std::os::unix::fs::symlink(&rules, fix.path.join("sub/.ignore")).unwrap();
        let walk = crate::for_each_index_doc(&fix.path, None, |_, _, _, _| Ok(())).unwrap();
        write_walk(&fix.index, &fix.path, &walk, std::time::SystemTime::now()).unwrap();
        std::fs::write(&rules, b"x.c\n").unwrap();
        let (files, _) = after_replay(&fix, &[]);
        assert_eq!(files.kinds(), [FRESH, IGNORED]);
    }

    /// A damaged row of `dirs.stamps` stops a search, as one of
    /// `manifest.bin` does: discovery and a replay fail, and re-running
    /// `index` is the way out.
    #[cfg(unix)]
    #[test]
    fn a_damaged_stamp_row_fails_discovery_and_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let fix = stage_reported(tmp.path(), &["a.c"]);
        let stamps = fix.index.join("dirs.stamps");
        let mut bytes = std::fs::read(&stamps).unwrap();
        *bytes.last_mut().unwrap() = 0xff;
        std::fs::write(&stamps, bytes).unwrap();
        std::fs::create_dir(fix.path.join("new")).unwrap();
        std::fs::write(fix.path.join("new/x.c"), b"x\n").unwrap();
        let want = format!(
            "error: {} holds a path that is not UTF-8; re-run `index`",
            stamps.display()
        );

        let mut files = open_files(&fix);
        files.record(Recorded::open(&fix.index).unwrap().unwrap());
        let mut out = Vec::new();
        let err = files
            .discover(fix.paths(), &fix.lens, &mut out)
            .unwrap_err();
        assert_eq!(err, want);
        assert!(out.is_empty(), "no warning, no walk of the tree");
        assert!(added_paths(&files, &fix).is_empty());

        let (_, got) = replayed(&fix, &["new/x.c"]);
        assert_eq!(got, Err(want));
    }
}
