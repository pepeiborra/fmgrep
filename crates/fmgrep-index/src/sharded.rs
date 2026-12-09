//! The index: one docfm FM-index per corpus shard, one blob per shard. Shard
//! doc ranges partition `0..num_docs` contiguously, so merging per-shard hits
//! is a concatenation of ascending disjoint lists.

mod build;
mod shard;

use std::borrow::Cow;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use crate::{Document, UNIFIED_SEPARATOR};

use crate::blobs::{Blob, BlobSink, BlobSlots, labels_of, map_slots};
use crate::docs::{Cut, Cuts};
use crate::fold::{fold_intervals, locate_intervals, walked_count};
use crate::pattern::PreparedPattern;
use crate::plan::{plan_from_labels, shard_label, shard_text_bytes};
use crate::pool::SERIAL_SHARDS;
use crate::probe::{Answer, Query};
use crate::sharded::build::{build_shards, refuse};
use crate::sharded::shard::{Shard, ShardMeta, Structure, encode_shard, sample_probes, self_check};

/// Rows a locate sample takes per shard.
const SAMPLE_ROWS: u64 = 256;
/// Contiguous rows per sampled chunk: a few batches of docfm's lanes.
const SAMPLE_CHUNK: u64 = 64;

// The shard text's separator is docfm's document end.
const _: () = assert!(docfm::DOC_END == UNIFIED_SEPARATOR);

/// `term`, unless it is empty or holds the separator: it then matches nothing.
fn literal_term(term: &[u8]) -> Option<&[u8]> {
    (!term.is_empty() && !term.contains(&UNIFIED_SEPARATOR)).then_some(term)
}

/// The text bytes of a shard, or `Err` if they are over docfm's limit,
/// before any of its bytes are read: it would otherwise fail deep inside the
/// build.
fn shard_size(cut: &Cut, max: u64) -> Result<u64, String> {
    let bytes = shard_text_bytes(&cut.lens);
    if bytes > max {
        return Err(format!(
            "error: docfm build: shard {} holds {bytes} text bytes, over docfm's \
             {max}-byte limit; lower FMGREP_SHARD_BYTES to split it",
            shard_label(&cut.docs),
        ));
    }
    Ok(bytes)
}

/// One shard: its documents, its text, its structure, its self-check. The
/// documents are dropped before construction.
fn build_one(cut: &Cut, docs: Cow<'_, [Document]>, text_len: u64) -> Shard {
    // A separator byte in a document would make hits unattributable and
    // poison its whole shard.
    if let Some(d) = docs.iter().find(|d| d.bytes.contains(&UNIFIED_SEPARATOR)) {
        refuse(format!("doc {:?} contains separator byte 0x00", d.path));
    }
    let meta = ShardMeta {
        docs: cut.docs.clone(),
    };
    let mut text = Vec::with_capacity(text_len as usize);
    for d in docs.iter() {
        text.extend_from_slice(&d.bytes);
        text.push(UNIFIED_SEPARATOR);
    }
    // Sampled before the documents go, so the check outlives them.
    let probes = sample_probes(&docs);
    drop(docs);
    // `text` moves into the structure: no shard text stays live.
    let built = docfm::FmIndex::build(text).unwrap_or_else(|e| refuse(e.to_string()));
    let structure = docfm::FmIndex::view(Blob::Owned(built.into_bytes()))
        .unwrap_or_else(|e| refuse(e.to_string()));
    let structure = meta.admit(structure).unwrap_or_else(|e| refuse(e));
    let count = |term: &[u8]| structure.cursor().extend_front(term).count();
    let locate = |term: &[u8], visit: &mut dyn FnMut(usize)| structure.locate(term, visit);
    if !self_check(&count, &locate, meta.docs.len(), &probes) {
        refuse("locate self-check failed".to_string());
    }
    Shard {
        structure,
        meta,
        text_len,
    }
}

/// µs per occurrence locating `rows` rows of `shard`'s commonest capital, in
/// chunks spread through its rows; fastest of 3 passes over the same rows.
/// Capitals mostly start words, as the literals a search locates do. None
/// when the shard fails a locate: the search reports it.
fn sample_locate(shard: &Structure, rows: u64) -> Option<f64> {
    let root = shard.cursor();
    let byte = (b'A'..=b'Z').max_by_key(|&b| root.extend_front(&[b]).count())?;
    let cursor = root.extend_front(&[byte]);
    if cursor.count() < rows {
        return None;
    }
    let chunks = rows.div_ceil(SAMPLE_CHUNK);
    let stride = cursor.count() / chunks;
    let len = SAMPLE_CHUNK.min(stride);
    let mut docs = Vec::with_capacity(rows as usize);
    let mut fastest = f64::INFINITY;
    for _ in 0..3 {
        docs.clear();
        let start = Instant::now();
        for chunk in 0..chunks {
            let at = chunk * stride;
            cursor
                .rows(at..at + len)
                .locate(&mut |d| docs.push(d))
                .ok()?;
        }
        fastest = fastest.min(start.elapsed().as_secs_f64());
    }
    Some(fastest * 1e6 / (chunks * len) as f64)
}

/// One shard's documents, borrowed when the caller already holds them.
type SlotDocs<'d> = Result<Cow<'d, [Document]>, String>;

/// Build every shard `cuts` closes into `emit`, ascending: each shard's
/// documents are read by `read`, never the corpus's.
fn build_each<'d>(
    cuts: &Cuts,
    cap: u64,
    window: Option<usize>,
    read: &(dyn Fn(&Cut) -> SlotDocs<'d> + Sync),
    emit: &mut dyn FnMut(usize, Shard) -> Result<(), String>,
) -> Result<(), String> {
    let build = |cut: &Cut| {
        let text_len = shard_size(cut, docfm::MAX_TEXT_BYTES)?;
        Ok(build_one(cut, read(cut)?, text_len))
    };
    build_shards(cuts, cap, window, &build, emit)
}

/// Every shard's structure and doc bookkeeping; a loaded shard is a view
/// over the mapped `blobs.shard`.
pub struct DocfmIndex {
    metas: Vec<ShardMeta>,
    shards: Vec<Structure>,
    total_docs: usize,
}

/// `e`, a failed locate, as the search's error line: the label of the
/// shard in `blobs.shard` first, then what to do.
fn in_shard(meta: &ShardMeta, e: docfm::Error) -> String {
    format!(
        "error: {}: {e}; re-run `fmgrep index`",
        shard_label(&meta.docs)
    )
}

/// One shard's fold walk: the intervals of its matches, or the bound the
/// walk gave up with.
type ShardWalk<'a> = (
    &'a ShardMeta,
    &'a Structure,
    Result<Vec<docfm::Cursor<'a>>, u64>,
);

/// A case-folded term walked once in each shard of a cover. It is counted,
/// then maybe located, without a second walk.
pub struct Walk<'a> {
    shards: Vec<ShardWalk<'a>>,
    /// The pattern's required literal: a shard whose walk gave up falls
    /// back to it, as [`Query::Regex`] does.
    anchor: Option<Vec<u8>>,
    us: u64,
    /// The longest one shard took to locate, ns; 0 until located.
    slowest_ns: AtomicU64,
    /// The most a shard's parallel walks saved when located, µs.
    saved_us: AtomicU64,
}

impl Walk<'_> {
    /// The walk's wall time, µs.
    pub fn us(&self) -> u64 {
        self.us
    }

    /// Once located, the longest one shard took, µs, with what its
    /// parallel walks saved: the locate's work in its busiest shard,
    /// without the cost of starting it.
    pub fn slowest_us(&self) -> Option<f64> {
        match self.slowest_ns.load(Ordering::Relaxed) {
            0 => None,
            ns => Some(ns as f64 / 1000.0),
        }
    }

    /// Each walked shard's nonzero count, as [`Query::Count`] answers a
    /// literal's.
    pub fn counts(&self) -> Vec<(Range<usize>, u64)> {
        (self.shards.iter())
            .map(|(meta, _, walk)| (meta.docs.clone(), walked_count(walk)))
            .filter(|&(_, n)| n > 0)
            .collect()
    }

    /// [`Query::Regex`]'s candidates, located from the intervals, for the
    /// walked shards overlapping `within`. A shard's time counts what its
    /// parallel walks saved: it is its work.
    fn docs(&self, within: Option<&[Range<usize>]>) -> Result<Vec<usize>, String> {
        let docs = |(meta, s, walk): &ShardWalk<'_>| match within.is_none_or(|w| meta.overlaps(w)) {
            true => {
                let start = Instant::now();
                let (docs, saved) = docfm::saved_by_tasks(|| {
                    let hits = walk.as_ref().ok().map(|live| locate_intervals(live));
                    let hits = hits.transpose()?;
                    meta.docs_at(s, hits, self.anchor.as_deref())
                });
                let ns = (start.elapsed() + saved).as_nanos().max(1) as u64;
                self.slowest_ns.fetch_max(ns, Ordering::Relaxed);
                (self.saved_us).fetch_max(saved.as_micros() as u64, Ordering::Relaxed);
                docs.map_err(|e| in_shard(meta, e))
            }
            false => Ok(Vec::new()),
        };
        // The first error in shard order, whichever shard failed first.
        let docs: Vec<Result<Vec<usize>, String>> = match self.shards.len() <= 1 {
            true => self.shards.iter().map(docs).collect(),
            false => self.shards.par_iter().map(docs).collect(),
        };
        let docs: Vec<Vec<usize>> = docs.into_iter().collect::<Result<_, _>>()?;
        Ok(docs.concat())
    }
}

impl DocfmIndex {
    /// Persist each shard and drop it: the documents, texts and FM-indexes of the shards in flight,
    /// never the corpus. `window` is the shards in flight; `None` derives it
    /// from the build budget. Returns the index size in bytes.
    pub fn build_into(
        cuts: &Cuts,
        cap: u64,
        window: Option<usize>,
        store_docs: bool,
        sink: &mut BlobSink,
    ) -> Result<u64, String> {
        let mut index_size_bytes = 0u64;
        build_each(
            cuts,
            cap,
            window,
            &|cut| cuts.read(cut).map(Cow::Owned),
            &mut |_slot, shard| {
                index_size_bytes += shard.size_bytes(store_docs);
                sink.write_slot(|out| encode_shard(&shard.structure, &shard.meta.docs, out))
            },
        )?;
        Ok(index_size_bytes)
    }

    /// Check the labels against the `num_docs` documents, then open the
    /// shards of the persisted slots that overlap `within` (every shard
    /// without it), re-deriving the plan from the labels. The index answers
    /// for `within` only: its queries must stay inside it. `blobs.shard`
    /// must not change while loaded.
    ///
    /// Each shard is checked on its own, so all are checked at once; the
    /// error is the lowest failing slot's, as a pass in slot order finds it.
    pub fn load(
        blobs: &BlobSlots<'_>,
        num_docs: usize,
        within: Option<&[Range<usize>]>,
    ) -> Result<Self, String> {
        let plan = plan_from_labels(labels_of(blobs), num_docs)?;
        let open: Vec<(usize, ShardMeta)> = (plan.into_iter().enumerate())
            .map(|(slot, docs)| (slot, ShardMeta { docs }))
            .filter(|(_, meta)| within.is_none_or(|w| meta.overlaps(w)))
            .collect();
        let slots: Vec<usize> = open.iter().map(|&(slot, _)| slot).collect();
        let blob_of = map_slots(blobs, &slots)?;
        let admit = |((slot, meta), blob): ((usize, ShardMeta), Blob)| -> Result<(ShardMeta, Structure), String> {
            let structure =
                docfm::FmIndex::view(blob).map_err(|e| format!("shard slot {slot}: {e}"))?;
            let structure = meta
                .admit(structure)
                .map_err(|e| format!("shard slot {slot}: {e}"))?;
            Ok((meta, structure))
        };
        let checked: Vec<Result<(ShardMeta, Structure), String>> = if open.len() <= SERIAL_SHARDS {
            open.into_iter().zip(blob_of).map(admit).collect()
        } else {
            open.into_par_iter().zip(blob_of).map(admit).collect()
        };
        let (metas, shards) = checked
            .into_iter()
            .collect::<Result<(Vec<_>, Vec<_>), _>>()?;
        Ok(Self {
            metas,
            shards,
            total_docs: num_docs,
        })
    }

    /// Check the data of every shard against its header, which opening a
    /// shard does not read: all shards at once, and the error is the lowest
    /// failing shard's, named by its label, as a failed locate names it.
    pub fn verify(&self) -> Result<(), String> {
        let checked: Vec<Result<(), String>> = (self.shards.par_iter().zip(&self.metas))
            .map(|(shard, meta)| {
                (shard.verify()).map_err(|e| format!("{}: {e}", shard_label(&meta.docs)))
            })
            .collect();
        checked.into_iter().collect()
    }

    /// The index of no document.
    pub fn empty() -> Self {
        Self {
            metas: Vec::new(),
            shards: Vec::new(),
            total_docs: 0,
        }
    }

    /// Documents this index answers for.
    pub fn num_files_indexed(&self) -> usize {
        self.total_docs
    }

    /// Warm µs per located occurrence, sampled; None when no shard is wide enough.
    pub fn locate_us(&self) -> Option<f64> {
        let last = self.shards.len().checked_sub(1)?;
        let mut picks = vec![0, last / 2, last];
        picks.dedup();
        let mut us: Vec<f64> = picks
            .par_iter()
            .filter_map(|&i| sample_locate(&self.shards[i], SAMPLE_ROWS))
            .collect();
        us.sort_by(f64::total_cmp);
        us.get(us.len() / 2).copied()
    }

    /// Per-shard hits of the shards overlapping `within` (all when None),
    /// concatenated in shard order, so the result stays ascending. Raises
    /// `saved` to the most a shard's parallel walks saved, µs. A shard that
    /// fails fails the call, named.
    fn map_shards<T, F>(
        &self,
        within: Option<&[Range<usize>]>,
        saved: &AtomicU64,
        hits: F,
    ) -> Result<Vec<T>, String>
    where
        T: Send,
        F: Fn(&Structure, &ShardMeta) -> Result<Vec<T>, docfm::Error> + Sync,
    {
        let hits = |(s, m): (&Structure, &ShardMeta)| match within.is_none_or(|w| m.overlaps(w)) {
            true => {
                let (hits, by_tasks) = docfm::saved_by_tasks(|| hits(s, m));
                saved.fetch_max(by_tasks.as_micros() as u64, Ordering::Relaxed);
                hits.map_err(|e| in_shard(m, e))
            }
            false => Ok(Vec::new()),
        };
        let shards = self.shards.iter().zip(&self.metas);
        // The results first, then the first error in shard order: which
        // damaged shard a failing search names does not depend on timing.
        let hits: Vec<Result<Vec<T>, String>> = match self.shards.len() <= 1 {
            true => shards.map(hits).collect(),
            false => (self.shards.par_iter().zip(&self.metas))
                .map(hits)
                .collect(),
        };
        let hits: Vec<Vec<T>> = hits.into_iter().collect::<Result<_, _>>()?;
        Ok(hits.into_iter().flatten().collect())
    }

    /// Each shard's nonzero `count`, for the shards overlapping `within`.
    /// Sequential: a count is cheap next to a locate.
    fn shard_counts(
        &self,
        within: Option<&[Range<usize>]>,
        count: impl Fn(&Structure, &ShardMeta) -> u64,
    ) -> Vec<(Range<usize>, u64)> {
        let kept = |(_, m): &(&Structure, &ShardMeta)| within.is_none_or(|w| m.overlaps(w));
        (self.shards.iter().zip(&self.metas).filter(kept))
            .map(|(s, meta)| (meta.docs.clone(), count(s, meta)))
            .filter(|&(_, n)| n > 0)
            .collect()
    }

    /// `pattern`'s fold walk in each shard overlapping `within`, the shards
    /// in parallel as a locate runs them; `None` without a fold plan.
    pub fn walk(
        &self,
        pattern: &PreparedPattern,
        within: Option<&[Range<usize>]>,
    ) -> Option<Walk<'_>> {
        let start = Instant::now();
        let plan = pattern.fold()?;
        let kept = |(_, m): &(&Structure, &ShardMeta)| within.is_none_or(|w| m.overlaps(w));
        let shards = match self.shards.len() <= 1 {
            true => (self.shards.iter().zip(&self.metas).filter(kept))
                .map(|(s, m)| (m, s, fold_intervals(s.cursor(), plan)))
                .collect(),
            false => (self.shards.par_iter().zip(&self.metas).filter(kept))
                .map(|(s, m)| (m, s, fold_intervals(s.cursor(), plan)))
                .collect(),
        };
        let anchor = crate::pattern::anchor(pattern).map(<[u8]>::to_vec);
        let us = start.elapsed().as_micros() as u64;
        #[cfg(any(test, feature = "test-support"))]
        let us = crate::hooks::WALK_US.get().unwrap_or(us);
        Some(Walk {
            shards,
            anchor,
            us,
            slowest_ns: AtomicU64::new(0),
            saved_us: AtomicU64::new(0),
        })
    }

    /// Literal term: ascending `(doc, count)`, zero counts omitted. Complete:
    /// the FM-index answers every document, no fetch. An empty term or one
    /// holding the separator counts 0 everywhere. Counts are document-wide
    /// and overlapping, which is rg's only for a literal that can neither
    /// overlap itself nor cross a line.
    fn probe_literal(
        &self,
        term: &[u8],
        within: Option<&[Range<usize>]>,
        saved: &AtomicU64,
    ) -> Result<Vec<(usize, u64)>, String> {
        match literal_term(term) {
            Some(term) => self.map_shards(within, saved, |s, meta| meta.counts(s, term)),
            None => Ok(Vec::new()),
        }
    }

    /// Docs that could match `pattern`; the rest count 0 with no fetch.
    fn regex_candidates(
        &self,
        pattern: &PreparedPattern,
        within: Option<&[Range<usize>]>,
        saved: &AtomicU64,
    ) -> Result<Option<Vec<usize>>, String> {
        if !crate::pattern::narrows(pattern) {
            return Ok(None);
        }
        let docs = self.map_shards(within, saved, |s, meta| meta.regex_docs(s, pattern))?;
        Ok(Some(docs))
    }

    /// One answer per query, in order; shards outside ascending disjoint
    /// `within` answer nothing. An error names the shard whose blob a locate
    /// found damaged.
    pub fn probe_all(
        &self,
        queries: &[Query<'_>],
        within: Option<&[Range<usize>]>,
    ) -> Result<Vec<Answer>, String> {
        queries
            .iter()
            .map(|q| {
                let start = Instant::now();
                // The most a shard's parallel walks saved, µs.
                let saved = AtomicU64::new(0);
                let mut counts = Vec::new();
                let (exact, candidates) = match *q {
                    Query::Literal(term) => {
                        (self.probe_literal(term, within, &saved)?, Some(Vec::new()))
                    }
                    Query::LiteralWithin { term, within: w } => {
                        let exact = match literal_term(term) {
                            Some(term) => {
                                self.map_shards(within, &saved, |s, meta| match meta.overlaps(w) {
                                    true => meta.counts(s, term),
                                    false => Ok(Vec::new()),
                                })?
                            }
                            None => Vec::new(),
                        };
                        (exact, Some(Vec::new()))
                    }
                    Query::Count(term) => {
                        counts = self.shard_counts(within, |s, meta| {
                            literal_term(term).map_or(0, |term| meta.count(s, term))
                        });
                        (Vec::new(), Some(Vec::new()))
                    }
                    Query::Regex(pattern) => {
                        (Vec::new(), self.regex_candidates(pattern, within, &saved)?)
                    }
                    Query::Walked(walk) => {
                        let docs = walk.docs(within)?;
                        saved.fetch_max(walk.saved_us.load(Ordering::Relaxed), Ordering::Relaxed);
                        (Vec::new(), Some(docs))
                    }
                };
                Ok(Answer {
                    exact,
                    candidates,
                    probe_us: start.elapsed().as_micros() as u64,
                    saved_us: saved.into_inner(),
                    counts,
                })
            })
            .collect()
    }
}

#[cfg(test)]
impl DocfmIndex {
    /// Build at `cap` from documents already in memory, every shard resident:
    /// the in-process oracle for the persist path.
    fn build_with_cap(docs: &[Document], cap: u64) -> Self {
        let lens: Vec<u64> = docs.iter().map(|d| d.bytes.len() as u64).collect();
        let paths: Vec<String> = docs.iter().map(|d| d.path.clone()).collect();
        let cuts = Cuts::closed(None, crate::plan::plan_shards(&lens, cap), &lens, &paths)
            .unwrap_or_else(|e| refuse(e));
        let (mut metas, mut shards) = (Vec::new(), Vec::new());
        build_each(
            &cuts,
            cap,
            None,
            &|cut| Ok(Cow::Borrowed(&docs[cut.docs.clone()])),
            &mut |_slot, shard| {
                metas.push(shard.meta);
                shards.push(shard.structure);
                Ok(())
            },
        )
        .unwrap_or_else(|e| refuse(e));
        Self {
            metas,
            shards,
            total_docs: docs.len(),
        }
    }

    /// The files layout's size accounting.
    fn index_size_bytes(&self) -> u64 {
        self.shards.iter().map(|s| s.heap_bytes()).sum()
    }

    /// Slot count this index persists.
    fn blob_slots(&self) -> usize {
        self.metas.len()
    }

    /// Stream slot `slot` into `out`; its manifest inventory label.
    fn encode_into(&self, slot: usize, out: &mut dyn std::io::Write) -> Result<String, String> {
        let (Some(structure), Some(meta)) = (self.shards.get(slot), self.metas.get(slot)) else {
            return Err(format!(
                "blob slot {slot} out of range for a {}-shard index",
                self.metas.len()
            ));
        };
        encode_shard(structure, &meta.docs, out)
    }
}

#[cfg(test)]
mod tests;
