use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use rayon::prelude::*;

use crate::diagnostic::Diagnostic;
use crate::manifest::{Checked, DOCS_SHARD, EndTable, FileTable, Manifest};
use crate::pool;
use crate::source::{Files, Index, Learned, Recorded, Stamps};

/// One positional `read` at `off`, leaving the handle's cursor untouched:
/// `read_at` on Unix, `seek_read` on Windows, a cloned-handle seek+read
/// elsewhere (same bytes, one extra fd).
fn pread_once(file: &std::fs::File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_at(buf, off)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        file.seek_read(buf, off)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read as _, Seek as _};
        let mut clone = file.try_clone()?;
        clone.seek(std::io::SeekFrom::Start(off))?;
        clone.read(buf)
    }
}

/// Positional `read_exact` at `off`: one handle serves any thread and any
/// sequence with no seek syscall and no cursor cross-talk. Short reads
/// (truncated shard) surface as `UnexpectedEof`, never a silent short buffer.
fn pread_exact(file: &std::fs::File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        match pread_once(file, buf, off)? {
            0 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            n => {
                off += n as u64;
                buf = &mut buf[n..];
            }
        }
    }
    Ok(())
}

/// Buffers of at least this many bytes are kept between queries (the inline
/// limit of small fetches: smaller ones are cheap to allocate).
const SPARE_MIN: usize = pool::INLINE_BYTES;

/// Ceiling on the bytes of buffers kept between queries.
const SPARE_BYTES: usize = 128 << 20;

/// Large read buffers kept between the queries of a server. A fresh buffer of
/// tens of MB is mapped by the allocator and faulted in page by page on every
/// query (glibc does so for any size over 32 MiB); a kept one is not.
#[derive(Default)]
struct Spare(Mutex<Vec<Vec<u8>>>);

impl Spare {
    /// The smallest kept buffer of at least `len` bytes and at most twice
    /// that, for a `len` of `SPARE_MIN` or more: the best fit, so concurrent
    /// reads do not swap buffers. A much larger one is left for a read of its
    /// own size: a small read that took it would force the big document to
    /// allocate fresh, and would resize the buffer over the difference.
    fn take(&self, len: usize) -> Option<Vec<u8>> {
        if len < SPARE_MIN {
            return None;
        }
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let i = (0..kept.len())
            .filter(|&i| (len..=len.saturating_mul(2)).contains(&kept[i].capacity()))
            .min_by_key(|&i| kept[i].capacity())?;
        Some(kept.swap_remove(i))
    }

    /// Keeps `buf` if it is large and fits the ceiling, dropping the smallest
    /// kept buffers to make room.
    fn keep(&self, buf: Vec<u8>) {
        if buf.capacity() < SPARE_MIN || buf.capacity() > SPARE_BYTES {
            return;
        }
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.push(buf);
        kept.sort_unstable_by_key(Vec::capacity);
        let mut total: usize = kept.iter().map(Vec::capacity).sum();
        while total > SPARE_BYTES {
            total -= kept.remove(0).capacity();
        }
    }
}

/// A `len`-byte buffer, recycled from `spare` or `pool` when one is big
/// enough. A pooled one is zeroed; a spare one only past its old length, since
/// every read that returns it fills all `len` bytes.
fn fetch_buffer(
    spare: &Spare,
    pool: &mut Vec<Vec<u8>>,
    pool_bytes: &mut u64,
    len: usize,
) -> Vec<u8> {
    if let Some(mut buf) = spare.take(len) {
        buf.resize(len, 0);
        buf
    } else if let Some(i) = pool.iter().rposition(|b| b.capacity() >= len) {
        let mut buf = pool.swap_remove(i);
        *pool_bytes -= buf.capacity() as u64;
        buf.clear();
        buf.resize(len, 0);
        buf
    } else {
        vec![0u8; len]
    }
}

/// Ceiling on buffer bytes pinned per fetch-worker pool: returns past this are
/// dropped instead of pooled, so pools stay O(batch), not O(candidate set).
const MAX_POOL_BYTES_PER_WORKER: u64 = 1 << 18;

/// One pool thread's shard handle, opened on first read, and buffer free-list.
#[derive(Default)]
struct FetchWorker {
    file: Option<std::fs::File>,
    pool: Vec<Vec<u8>>,
    pool_bytes: u64,
}

#[derive(Clone)]
enum Source {
    Shard { path: PathBuf },
    Files(Arc<Files>),
}

/// Exact per-document counts and candidate documents of a term.
pub(crate) type Hits = (Vec<(usize, u64)>, Vec<usize>);

/// The query's one read path for document bytes, from `docs.shard` or the
/// indexed files, with a cross-term cache cleared per query. Nothing is
/// opened until a batch has a non-empty read.
pub struct DocStore {
    source: Source,
    /// The manifest's document ends, shared, not copied.
    lens: EndTable,
    cache: HashMap<usize, Vec<u8>>,
    cached_bytes: u64,
    max_cached_bytes: u64,
    /// Large buffers kept across queries, shared by `share`.
    spare: Arc<Spare>,
    /// Stale bytes pinned this query, outside `cached_bytes`.
    stale_bytes: u64,
    /// As of `epoch`: [`Self::stale`], [`Self::changed`], and every added
    /// slot's path.
    unscreened: Vec<usize>,
    changed: Vec<usize>,
    added: Arc<[String]>,
    epoch: usize,
    /// What this query leaves out, and [`Self::stale`] less it.
    skip: Skip,
    scanned: Vec<usize>,
    #[cfg(test)]
    fetches: u64,
    #[cfg(test)]
    hits: u64,
}

/// The files a query leaves out, because its client searches them itself:
/// each entry a root-relative path, or `d/` for every file below `d`, and
/// `/` for every file.
#[derive(Default)]
pub struct Skip {
    /// Ascending disjoint ranges of the manifest's ids.
    ranges: Vec<std::ops::Range<usize>>,
    entries: Vec<String>,
}

impl Skip {
    /// `entries` over ascending `files`, whose text a server checked at
    /// start.
    pub fn new(mut entries: Vec<String>, files: Checked<'_>) -> Self {
        entries.sort_unstable();
        entries.dedup();
        let all = files.len();
        let mut ranges: Vec<std::ops::Range<usize>> = entries
            .iter()
            .map(|e| {
                if e == "/" {
                    return 0..all;
                }
                let lo = files.partition_point(0..all, |f| f < e.as_str());
                let hi = match e.ends_with('/') {
                    true => files.partition_point(lo..all, |f| f.starts_with(e.as_str())),
                    false => lo + usize::from(files.get(lo) == Some(e.as_str())),
                };
                lo..hi
            })
            .filter(|r| !r.is_empty())
            .collect();
        ranges.sort_unstable_by_key(|r| r.start);
        let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(ranges.len());
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        Self {
            ranges: merged,
            entries,
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether manifest doc `id` is left out.
    fn holds_id(&self, id: usize) -> bool {
        let at = self.ranges.partition_point(|r| r.end <= id);
        self.ranges.get(at).is_some_and(|r| r.contains(&id))
    }

    /// Whether a file at `path`, not in the manifest, is left out.
    fn holds_path(&self, path: &str) -> bool {
        if self
            .entries
            .binary_search_by(|e| e.as_str().cmp("/"))
            .is_ok()
        {
            return true;
        }
        let at = self.entries.partition_point(|e| e.as_str() <= path);
        // The greatest entry at or before `path`, then its parents' dirs.
        self.entries[..at]
            .iter()
            .rev()
            .any(|e| e == path || (e.ends_with('/') && path.starts_with(e.as_str())))
    }

    /// The manifest ids left out.
    fn ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranges.iter().flat_map(|r| r.clone())
    }
}

/// Ceiling on bytes pinned by the cross-term cache: small overlaps (the usual
/// shape) dedup fully, larger candidate unions bypass and re-read per term.
const MAX_CACHED_BYTES: u64 = 1 << 20;

/// Ceiling on stale docs' bytes pinned for every term of a query.
const STALE_CACHE_BYTES: u64 = 64 << 20;

/// When a files-layout load asks watchman what changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// A search's: at load, on a tree of 50,000 files or more.
    Load,
    /// A server's: at load and before each query, at any size.
    EachQuery,
    /// A server's of a tree that does not change: never.
    Never,
}

impl DocStore {
    /// The manifest's layout. Stored docs ignore `corpus_root`; a missing
    /// `docs.shard` surfaces only on the first non-empty fetch. The files
    /// layout maps `docs.stamps` and reads the walk record, and
    /// checks `corpus_root` (else the manifest's) is a directory; it asks
    /// watchman as `ask` says.
    pub fn open(
        index_dir: &Path,
        manifest: &Manifest,
        corpus_root: Option<&Path>,
        ask: Ask,
    ) -> Result<Self, String> {
        let source = match (manifest.store_docs, corpus_root) {
            (true, _) => Source::Shard {
                path: index_dir.join(DOCS_SHARD),
            },
            (false, root) => {
                let root = manifest.tree(root);
                let stamps = Stamps::open(index_dir, manifest.files.len())?;
                let mut files = Files::open(root, stamps, manifest.files.len())?;
                files.exclude(index_dir);
                if let Some(recorded) = Recorded::open(index_dir)? {
                    files.record(recorded);
                }
                // As given if it does not resolve: the record's name only.
                let dir = index_dir.canonicalize();
                let index = Index {
                    dir: dir.unwrap_or_else(|_| index_dir.to_path_buf()),
                    started_ns: manifest.index_started_ns,
                };
                if ask != Ask::Never {
                    files.ask(index, ask == Ask::EachQuery);
                }
                Source::Files(Arc::new(files))
            }
        };
        Ok(Self::of(source, manifest.doc_ends.clone()))
    }

    /// The text files `rels` under `root`, which no index describes: each
    /// is read whole by every term that scans it.
    pub fn listed(root: PathBuf, rels: &[String]) -> Result<Self, String> {
        let files = Files::listed(root, rels)?;
        Ok(Self::of(
            Source::Files(Arc::new(files)),
            EndTable::default(),
        ))
    }

    /// The same documents for another query at once: what is known of the
    /// tree is shared, the cache and the skip list are the new store's own.
    pub fn share(&self) -> Self {
        Self {
            spare: self.spare.clone(),
            ..Self::of(self.source.clone(), self.lens.clone())
        }
    }

    fn of(source: Source, lens: EndTable) -> Self {
        Self {
            source,
            lens,
            cache: HashMap::new(),
            cached_bytes: 0,
            max_cached_bytes: MAX_CACHED_BYTES,
            spare: Arc::default(),
            stale_bytes: 0,
            unscreened: Vec::new(),
            changed: Vec::new(),
            added: Arc::new([]),
            epoch: 0,
            skip: Skip::default(),
            scanned: Vec::new(),
            #[cfg(test)]
            fetches: 0,
            #[cfg(test)]
            hits: 0,
        }
    }

    #[cfg(test)]
    fn shard(path: PathBuf, doc_lens: &[u64]) -> Result<Self, String> {
        Ok(Self::of(
            Source::Shard { path },
            EndTable::from_lengths(doc_lens.iter().copied())?,
        ))
    }

    #[cfg(test)]
    fn files(files: Files, doc_lens: &[u64]) -> Self {
        Self::of(
            Source::Files(Arc::new(files)),
            EndTable::from_lengths(doc_lens.iter().copied()).unwrap(),
        )
    }

    /// Joined before it returns: the stale set is known on return.
    pub fn stat_all(&self, files: Checked<'_>, left_out: &mut Vec<Diagnostic>) {
        if let Source::Files(f) = &self.source {
            f.stat_all(files, &self.lens, left_out);
        }
    }

    /// Re-check what watchman and the saved baseline name instead of
    /// [`Self::stat_all`] and discovery, when they can say; stored docs
    /// need no check. A damaged row of the walk record is an error.
    pub fn replay(
        &self,
        files: &FileTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Learned, String> {
        match &self.source {
            Source::Files(f) => f.replay(files, &self.lens, left_out),
            Source::Shard { .. } => Ok(Learned::Stored),
        }
    }

    /// Why a server cannot use watchman at all; never for stored docs.
    pub fn refusal(&self) -> Option<String> {
        match &self.source {
            Source::Files(f) => f.refusal(),
            Source::Shard { .. } => None,
        }
    }

    /// Before a served query, re-check what watchman reports as changed
    /// since the last query; nothing for stored docs, or unless asked to.
    /// Whether it re-checked.
    pub fn recheck(
        &self,
        files: Checked<'_>,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<bool, String> {
        match &self.source {
            Source::Files(f) => f.recheck(files, &self.lens, left_out),
            Source::Shard { .. } => Ok(false),
        }
    }

    /// Once the stat pass and discovery, or the replay, are done: save the
    /// watchman token and what differs, once, in the user's cache: where,
    /// when this call saved it.
    pub fn checkpoint(
        &self,
        files: &FileTable,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Option<PathBuf>, String> {
        match &self.source {
            Source::Files(f) => f.checkpoint(files, left_out),
            Source::Shard { .. } => Ok(None),
        }
    }

    /// The ignore files seen moved or new since the index; `None` for
    /// stored docs, or an index that recorded no walk.
    pub fn ignores(&self) -> Option<Vec<String>> {
        match &self.source {
            Source::Files(f) => f.ignores(),
            Source::Shard { .. } => None,
        }
    }

    /// Whether the documents are read from `docs.shard`.
    pub fn stored(&self) -> bool {
        matches!(self.source, Source::Shard { .. })
    }

    /// Register the text files under the root that ascending `files` does
    /// not list; nothing for stored docs. A damaged row of the walk record
    /// is an error.
    pub fn discover(
        &self,
        files: Checked<'_>,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<(), String> {
        match &self.source {
            Source::Files(f) => f.discover(files, &self.lens, left_out),
            Source::Shard { .. } => Ok(()),
        }
    }

    /// Under verbose, note the added files: after the caller prints what a
    /// check or a discovery left out; nothing for stored docs.
    pub fn note_added(&self) {
        if let Source::Files(f) = &self.source {
            f.note_added();
        }
    }

    /// Paths by doc id, added docs included, as of the last [`Self::begin`]
    /// or [`Self::screen`].
    pub fn paths<'a>(&self, files: &'a FileTable) -> Paths<'a> {
        Paths {
            files,
            added: Arc::clone(&self.added),
        }
    }

    /// Whether the query has a file at `path`, or below it when it is a
    /// directory, among the indexed docs that are not gone and the added
    /// ones: a PATH that holds none names a file that no index has.
    pub fn holds(&self, files: &FileTable, path: &str) -> Result<bool, String> {
        let path = path.trim_end_matches('/');
        if path.is_empty() {
            return Ok(true);
        }
        let n = files.len();
        let at = files.partition_point(0..n, |p| p < path)?;
        if files.path(at)? == Some(path) && !self.is_gone(at) {
            return Ok(true);
        }
        let below = format!("{path}/");
        let mut id = files.partition_point(at..n, |p| p < below.as_str())?;
        while files.path(id)?.is_some_and(|p| p.starts_with(&below)) {
            if !self.is_gone(id) {
                return Ok(true);
            }
            id += 1;
        }
        let live = |slot: usize| self.unscreened.binary_search(&(n + slot)).is_ok();
        Ok((self.added.iter().enumerate())
            .any(|(slot, p)| live(slot) && (p == path || p.starts_with(&below))))
    }

    /// Start a query: drop the cache and its counters, and learn which docs
    /// are stale or gone.
    pub fn begin(&mut self) {
        self.cache.clear();
        self.cached_bytes = 0;
        self.stale_bytes = 0;
        #[cfg(test)]
        {
            self.fetches = 0;
            self.hits = 0;
        }
        self.refresh(true);
    }

    fn refresh(&mut self, force: bool) {
        let Source::Files(f) = &self.source else {
            return;
        };
        let epoch = f.epoch();
        if force || epoch != self.epoch {
            self.epoch = epoch;
            let snap = f.snapshot();
            self.changed = snap.gone;
            self.changed.extend_from_slice(&snap.stale);
            self.changed.sort_unstable();
            self.unscreened = snap.stale;
            self.unscreened.extend_from_slice(&snap.added);
            self.added = snap.names;
            self.scanned = self.unskipped();
        }
    }

    /// Leave out the files of `skip` until the next call; an empty one
    /// leaves out none.
    pub fn set_skip(&mut self, skip: Skip) {
        self.skip = skip;
        self.scanned = self.unskipped();
    }

    /// [`Self::stale`] less what the query leaves out.
    fn unskipped(&self) -> Vec<usize> {
        let mut scanned = self.unscreened.clone();
        if !self.skip.is_empty() {
            scanned.retain(|&id| !self.skipped(id));
        }
        scanned
    }

    /// Whether the query leaves out doc `id`, indexed or added.
    pub fn skipped(&self, id: usize) -> bool {
        match id.checked_sub(self.lens.len()) {
            None => self.skip.holds_id(id),
            Some(slot) => self
                .added
                .get(slot)
                .is_some_and(|p| self.skip.holds_path(p)),
        }
    }

    /// The stale docs then the added ones, ascending, as of the last
    /// [`Self::begin`] or [`Self::screen`], less what the query leaves
    /// out: every term scans them in full.
    pub fn stale(&self) -> &[usize] {
        &self.scanned
    }

    /// The shape of a full scan of the manifest's docs, less what the query
    /// leaves out: their count and their bytes. When `boms` asks, as for
    /// rg's JSON summary and `--stats`, the bytes are less leading UTF-8 BOMs, as rg's
    /// searcher strips them, and the BOMs of the docs left out are read: a
    /// read that fails is the query's error.
    pub fn corpus(&self, manifest: &Manifest, boms: bool) -> Result<(usize, u64), String> {
        let (mut docs, mut bytes) = (manifest.files.len(), manifest.num_bytes);
        if boms {
            bytes -= manifest.bom_bytes;
        }
        for id in self.skip.ids() {
            docs -= 1;
            let bom = if boms && self.has_bom(id)? { 3 } else { 0 };
            let len = self.lens.length(id)?;
            bytes = bytes.saturating_sub(len.saturating_sub(bom));
        }
        Ok((docs, bytes))
    }

    /// The leading UTF-8 BOM bytes of indexed doc `id` at `rel`: 3 or 0.
    pub fn bom(&self, id: usize, rel: &str) -> Result<u64, String> {
        use std::io::Read as _;
        let Source::Files(f) = &self.source else {
            return Ok(if self.has_bom(id)? { 3 } else { 0 });
        };
        let mut head = Vec::new();
        let read = std::fs::File::open(f.root().join(rel))
            .and_then(|file| file.take(3).read_to_end(&mut head));
        Ok(3 * u64::from(read.is_ok() && head == [0xEF, 0xBB, 0xBF]))
    }

    /// Whether indexed doc `id` starts with a UTF-8 BOM, as stored.
    fn has_bom(&self, id: usize) -> Result<bool, String> {
        let mut head = [0u8; 3];
        let range = self.lens.range(id)?;
        match &self.source {
            _ if range.end - range.start < 3 => return Ok(false),
            Source::Shard { path } => std::fs::File::open(path)
                .and_then(|f| pread_exact(&f, &mut head, range.start))
                .map_err(|e| format!("error: cannot read {}: {e}", path.display()))?,
            // A query that leaves files out needs a served commit, which
            // only stored docs have.
            Source::Files(_) => return Ok(false),
        }
        Ok(head == [0xEF, 0xBB, 0xBF])
    }

    /// The stale and gone docs, ascending, as of the last [`Self::begin`] or
    /// [`Self::screen`]: what the screen drops. Never an added doc.
    pub fn changed(&self) -> &[usize] {
        &self.changed
    }

    /// Indexed docs gone as of the last [`Self::begin`] or [`Self::screen`].
    pub fn gone(&self) -> usize {
        self.changed.len() - self.unscreened.partition_point(|&id| id < self.lens.len())
    }

    /// Drop the stale and gone docs, and those the query leaves out, from
    /// one term's answer, first catching up with changes seen since the
    /// last call.
    pub fn screen(&mut self, exact: &mut Vec<(usize, u64)>, candidates: &mut Vec<usize>) {
        self.refresh(false);
        self.screen_snapshot(exact, candidates);
    }

    /// Screen every leaf of an expression against the same snapshot.
    pub(crate) fn screen_all(&mut self, hits: &mut [Hits]) {
        self.refresh(false);
        for (exact, candidates) in hits {
            self.screen_snapshot(exact, candidates);
        }
    }

    fn screen_snapshot(&self, exact: &mut Vec<(usize, u64)>, candidates: &mut Vec<usize>) {
        if self.changed.is_empty() && self.skip.is_empty() {
            return;
        }
        let keep = |id: usize| self.changed.binary_search(&id).is_err() && !self.skip.holds_id(id);
        exact.retain(|&(id, _)| keep(id));
        candidates.retain(|&id| keep(id));
    }

    /// Whether indexed doc `id` was gone as of the last [`Self::begin`] or
    /// [`Self::screen`], or is one the query leaves out.
    pub fn is_gone(&self, id: usize) -> bool {
        self.changed.binary_search(&id).is_ok() && !self.is_stale(id) || self.skipped(id)
    }

    fn is_stale(&self, id: usize) -> bool {
        self.unscreened.binary_search(&id).is_ok()
    }

    /// Physical reads performed and cache hits served without a read.
    #[cfg(test)]
    fn fetches(&self) -> u64 {
        self.fetches
    }

    #[cfg(test)]
    fn hits(&self) -> u64 {
        self.hits
    }

    /// Byte range `(offset, len)` of doc `doc_idx` in its source: pure range
    /// math, resolved single-threaded up front so worker threads only read.
    fn range_of(&self, doc_idx: usize) -> Result<(u64, usize), String> {
        if doc_idx >= self.lens.len() && self.is_stale(doc_idx) {
            return Ok((0, 0));
        }
        if doc_idx >= self.lens.len() {
            return Err(format!(
                "error: doc id {doc_idx} out of range for index with {} doc(s)",
                self.lens.len()
            ));
        }
        let (lo, len) = match &self.source {
            Source::Shard { .. } => {
                let range = self.lens.range(doc_idx)?;
                (range.start, range.end - range.start)
            }
            // The files layout uses the length only as a stamp. A damaged one
            // stamps nothing: the stat pass has marked the document stale,
            // and it is read whole whatever length is asked for.
            Source::Files(_) => match self.lens.length(doc_idx) {
                Ok(len) => (0, len),
                Err(_) if self.is_stale(doc_idx) => (0, 0),
                Err(why) => return Err(why),
            },
        };
        let len: usize = len.try_into().map_err(|_| {
            format!("error: doc id {doc_idx} holds {len} bytes, past addressable memory")
        })?;
        Ok((lo, len))
    }
}

impl Source {
    /// Doc `doc_idx`'s `len` bytes at `lo`, into a spare or pooled buffer; `None`
    /// for an excluded file.
    #[allow(clippy::too_many_arguments)]
    fn read(
        &self,
        worker: &mut FetchWorker,
        spare: &Spare,
        files: &FileTable,
        doc_idx: usize,
        lo: u64,
        len: usize,
        left_out: &mut Vec<Diagnostic>,
    ) -> Result<Option<Vec<u8>>, String> {
        let FetchWorker {
            file,
            pool,
            pool_bytes,
        } = worker;
        // Taken only for a read of `len` bytes: a UTF-16 or stale file is read
        // whole and leaves the spare buffers to the others.
        let mut buffer = || fetch_buffer(spare, pool, pool_bytes, len);
        match self {
            Source::Shard { path, .. } => {
                let err = |e| format!("error: cannot read {}: {e}", path.display());
                let file = match file {
                    Some(file) => file,
                    None => file.insert(std::fs::File::open(path).map_err(err)?),
                };
                let mut buf = buffer();
                pread_exact(file, &mut buf, lo).map_err(err)?;
                Ok(Some(buf))
            }
            Source::Files(f) => match files.path(doc_idx)? {
                Some(rel) => Ok(f.read(doc_idx, rel, len, buffer, left_out)),
                None => Ok(f.read_added(doc_idx, left_out)),
            },
        }
    }
}

/// Fetch threads for the shard source.
pub fn fetch_threads() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1)
}

/// Docs whose bytes may be resident at once per streaming batch; each batch
/// waits for its slowest read, so small batches idle the readers.
const FETCH_STREAM_BATCH: usize = 256;

/// How one planned candidate is served: from the cross-term cache, from
/// nothing (a zero-length doc), or by a read of `(offset, len)`.
#[derive(Clone, Copy)]
enum Slot {
    Cached,
    Empty,
    Range(u64, usize),
}

/// Pin `bytes` in the cross-term cache under its byte budget (a stale doc's
/// under the stale one), else return it to a worker pool round-robin
/// (deterministic).
fn store_or_pool(
    docs: &mut DocStore,
    workers: &mut [Mutex<FetchWorker>],
    cursor: &mut usize,
    doc_idx: usize,
    bytes: Vec<u8>,
) {
    if docs.is_stale(doc_idx) && docs.stale_bytes + bytes.len() as u64 <= STALE_CACHE_BYTES {
        docs.stale_bytes += bytes.len() as u64;
        docs.cache.insert(doc_idx, bytes);
    } else if docs.cached_bytes + bytes.len() as u64 <= docs.max_cached_bytes {
        docs.cached_bytes += bytes.len() as u64;
        docs.cache.insert(doc_idx, bytes);
        debug_assert!(docs.cache.len() <= docs.lens.len() + docs.added.len());
    } else if bytes.capacity() >= SPARE_MIN {
        docs.spare.keep(bytes);
    } else if !workers.is_empty() {
        let w = *cursor % workers.len();
        *cursor += 1;
        let w = workers[w].get_mut().unwrap_or_else(PoisonError::into_inner);
        if w.pool_bytes + bytes.capacity() as u64 <= MAX_POOL_BYTES_PER_WORKER {
            w.pool_bytes += bytes.capacity() as u64;
            w.pool.push(bytes);
        }
    }
}

/// Doc paths by id: the manifest's, then the added docs'.
pub struct Paths<'a> {
    files: &'a FileTable,
    added: Arc<[String]>,
}

impl<'a> Paths<'a> {
    /// The manifest's paths and the added docs' paths `added`.
    #[cfg(test)]
    pub fn of(files: &'a FileTable, added: &[&str]) -> Self {
        Paths {
            files,
            added: added.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    /// The path of `doc`, checked; `None` past the added docs.
    pub fn path(&self, doc: usize) -> Result<Option<&str>, String> {
        match doc.checked_sub(self.files.len()) {
            None => self.files.path(doc),
            Some(slot) => Ok(self.added.get(slot).map(String::as_str)),
        }
    }

    /// Check the path of each of `docs`: before any of them is printed.
    pub fn check(&self, docs: impl IntoIterator<Item = usize>) -> Result<(), String> {
        docs.into_iter()
            .try_for_each(|doc| self.path(doc).map(drop))
    }

    /// The manifest's file table, without the added docs.
    pub fn indexed(&self) -> &FileTable {
        self.files
    }

    /// Added paths and their ids, after the indexed paths.
    pub fn added(&self) -> impl Iterator<Item = (usize, &str)> {
        (self.files.len()..).zip(self.added.iter().map(String::as_str))
    }

    /// The bytes of the path of `doc`: their order is the paths' order.
    fn raw(&self, doc: usize) -> Option<&[u8]> {
        match doc.checked_sub(self.files.len()) {
            None => self.files.raw(doc),
            Some(slot) => self.added.get(slot).map(String::as_bytes),
        }
    }

    /// Path order: id order between manifest docs, whose paths ascend.
    pub fn cmp(&self, a: usize, b: usize) -> Ordering {
        let n = self.files.len();
        if a < n && b < n {
            return a.cmp(&b);
        }
        self.raw(a).cmp(&self.raw(b)).then(a.cmp(&b))
    }

    /// Id-ascending `ids` into path order.
    pub fn sort(&self, ids: &mut [usize]) {
        if ids.last().is_some_and(|&id| id >= self.files.len()) {
            ids.sort_by(|&a, &b| self.cmp(a, b));
        }
    }
}

/// Sink for one streamed document: `(doc id, its bytes, the mapped value)`.
type Emit<'a, T> = dyn FnMut(usize, &[u8], T) -> Result<(), String> + 'a;

/// Fetch every candidate doc, map it over its bytes in parallel, and emit the
/// result single-threaded in `doc_ids` order (unique, ascending by path) as
/// each batch completes.
///
/// Cache state, counters and mapped values do not
/// depend on the thread count; one batch is resident at a time.
/// `max_threads` of 1 or less reads every batch on the caller; above 1, a batch
/// past [`pool::inline`] runs on the shared pool, whatever its size. Empty docs
/// (not stale) map over `&[]` with no I/O. An excluded file is skipped; a
/// missing or short shard, or an `emit` error, aborts loudly. An added file
/// that cannot be read adds an entry to `left_out`, in path order.
pub fn fetch_stream_parallel<T: Send>(
    docs: &mut DocStore,
    files: &FileTable,
    doc_ids: &[usize],
    max_threads: usize,
    map: &(dyn Fn(usize, &[u8]) -> T + Sync),
    emit: &mut Emit<'_, T>,
    left_out: &mut Vec<Diagnostic>,
) -> Result<(), String> {
    debug_assert!({
        let paths = docs.paths(files);
        doc_ids.windows(2).all(|w| paths.cmp(w[0], w[1]).is_lt())
    });
    // One plan: every range resolves before any read, so a range error never races a read.
    let mut plan: Vec<(usize, Slot)> = Vec::with_capacity(doc_ids.len());
    for &doc_idx in doc_ids {
        let slot = if docs.cache.contains_key(&doc_idx) {
            Slot::Cached
        } else {
            match docs.range_of(doc_idx)? {
                (_, 0) if !docs.is_stale(doc_idx) => Slot::Empty,
                (lo, len) => Slot::Range(lo, len),
            }
        };
        plan.push((doc_idx, slot));
    }
    // Allocate the caller's slot first. Looking up the pool size can start
    // its threads, so defer it until a batch needs them.
    let mut workers = vec![Mutex::<FetchWorker>::default()];
    for batch in plan.chunks(FETCH_STREAM_BATCH) {
        let ranges: Vec<(usize, u64, usize)> = batch
            .iter()
            .filter_map(|&(doc_idx, slot)| match slot {
                Slot::Range(lo, len) => Some((doc_idx, lo, len)),
                _ => None,
            })
            .collect();
        let bytes = ranges.iter().map(|r| r.2).fold(0, usize::saturating_add);
        // A stale document is read whole, whatever length the manifest recorded:
        // it counts for nothing here, so it never stays on the caller.
        let small = pool::inline(ranges.len(), bytes) && ranges.iter().all(|r| !docs.is_stale(r.0));
        if !small && max_threads > 1 && workers.len() == 1 {
            let threads = match &docs.source {
                Source::Shard { .. } => rayon::current_num_threads(),
                Source::Files(_) => {
                    pool::pool(pool::Kind::Files).map_or(1, rayon::ThreadPool::current_num_threads)
                }
            };
            workers.resize_with(threads, Mutex::default);
        }
        let slots = workers.len();
        let fetched: Vec<Result<_, String>> = if slots == 1 || small {
            // A few small documents: the threads cost more than the reads.
            let w = workers[0].get_mut().unwrap_or_else(PoisonError::into_inner);
            ranges
                .iter()
                .map(|&(doc_idx, lo, len)| {
                    let mut left = Vec::new();
                    let got =
                        docs.source
                            .read(w, &docs.spare, files, doc_idx, lo, len, &mut left)?;
                    let got = got.map(|bytes| {
                        let v = map(doc_idx, &bytes);
                        (bytes, v)
                    });
                    Ok((got, left))
                })
                .collect()
        } else {
            let run = || {
                ranges
                    .par_iter()
                    .map(|&(doc_idx, lo, len)| {
                        let w = &workers[rayon::current_thread_index().unwrap_or(0) % slots];
                        let mut w = w.lock().unwrap_or_else(PoisonError::into_inner);
                        let mut left = Vec::new();
                        let got = docs.source.read(
                            &mut w,
                            &docs.spare,
                            files,
                            doc_idx,
                            lo,
                            len,
                            &mut left,
                        )?;
                        drop(w);
                        let got = got.map(|bytes| {
                            let v = map(doc_idx, &bytes);
                            (bytes, v)
                        });
                        Ok((got, left))
                    })
                    .collect()
            };
            match docs.source {
                Source::Files(_) => pool::run(pool::Kind::Files, run),
                Source::Shard { .. } => run(),
            }
        };
        let fetched = fetched.into_iter().collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        for (_, slot) in batch {
            match slot {
                Slot::Cached => docs.hits += 1,
                _ => docs.fetches += 1,
            }
        }
        let mut read = fetched.into_iter();
        let mut cursor = 0usize;
        for &(doc_idx, slot) in batch {
            match slot {
                Slot::Cached => {
                    let raw = &docs.cache[&doc_idx];
                    let v = map(doc_idx, raw);
                    emit(doc_idx, raw, v)?;
                }
                Slot::Empty => emit(doc_idx, &[], map(doc_idx, &[]))?,
                Slot::Range(..) => {
                    let (got, left) = read.next().expect("one read per planned range");
                    left_out.extend(left);
                    if let Some((bytes, v)) = got {
                        emit(doc_idx, &bytes, v)?;
                        store_or_pool(docs, &mut workers, &mut cursor, doc_idx, bytes);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
