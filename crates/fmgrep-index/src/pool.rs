//! Thread pools built once per process, and the rule for when a small batch
//! stays on the calling thread.
//!
//! A search used to build a pool for every batch of reads or stats; now each
//! kind of work has one pool, built on first use. `RAYON_NUM_THREADS` caps
//! them all, and with one thread the work runs on the caller.

use std::sync::OnceLock;

use rayon::prelude::*;

/// Reads in flight from the files layout: `open(2)` contends past this.
const FILES_THREADS: usize = 4;
/// Reads at index time are latency-bound, not CPU-bound: few threads.
const READ_THREADS: usize = 8;
/// A stat of a file is latency-bound: many more threads than cores.
const STAT_THREADS: usize = 16;

/// Documents a fetch reads on the calling thread, at most, and ...
pub const INLINE_DOCS: usize = 4;
/// ... their bytes together, at most: a few large files are read and
/// scanned in parallel.
pub const INLINE_BYTES: usize = 1 << 20;

/// Shards a load opens on the calling thread, at most.
pub const SERIAL_SHARDS: usize = 2;

/// Whether a fetch of `docs` documents of `bytes` bytes together stays on
/// the calling thread: it takes both few documents and few bytes.
pub fn inline(docs: usize, bytes: usize) -> bool {
    docs <= INLINE_DOCS && bytes <= INLINE_BYTES
}

/// The kinds of work that have a pool.
#[derive(Clone, Copy)]
pub enum Kind {
    /// Reads of the files layout at search time.
    Files,
    /// Reads of the documents at index time.
    Reads,
    /// Stats of the indexed files.
    Stats,
}

/// `RAYON_NUM_THREADS`, when it is a positive number.
fn env_threads() -> Option<usize> {
    let n = std::env::var("RAYON_NUM_THREADS").ok()?.parse().ok()?;
    (n > 0).then_some(n)
}

fn threads(kind: Kind) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let cap = match kind {
        Kind::Files => cpus.min(FILES_THREADS),
        Kind::Reads => cpus.min(READ_THREADS),
        Kind::Stats => STAT_THREADS,
    };
    env_threads().map_or(cap, |n| cap.min(n))
}

/// The pool of `kind`, or None when it has one thread: no worker is started.
pub fn pool(kind: Kind) -> Option<&'static rayon::ThreadPool> {
    static POOLS: [OnceLock<Option<rayon::ThreadPool>>; 3] =
        [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    POOLS[kind as usize]
        .get_or_init(|| {
            let n = threads(kind);
            if n <= 1 {
                return None;
            }
            rayon::ThreadPoolBuilder::new()
                .num_threads(n)
                .thread_name(move |i| {
                    format!("fmgrep-{}-{i}", ["files", "reads", "stats"][kind as usize])
                })
                .build()
                .ok()
        })
        .as_ref()
}

/// Run `f` on the pool of `kind`, or on the caller when it has none.
pub fn run<R: Send>(kind: Kind, f: impl FnOnce() -> R + Send) -> R {
    match pool(kind) {
        Some(pool) => pool.install(f),
        None => f(),
    }
}

/// `f` of each item in order: on the caller up to `inline_max` items, else
/// on the pool of `kind`.
pub fn map<T: Sync, R: Send>(
    kind: Kind,
    items: &[T],
    inline_max: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    if items.len() > inline_max
        && let Some(pool) = pool(kind)
    {
        return pool.install(|| items.par_iter().map(&f).collect());
    }
    items.iter().map(f).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_is_built_once_within_its_cap() {
        for (kind, cap) in [
            (Kind::Files, FILES_THREADS),
            (Kind::Reads, READ_THREADS),
            (Kind::Stats, STAT_THREADS),
        ] {
            match (pool(kind), pool(kind)) {
                (Some(a), Some(b)) => {
                    assert!(std::ptr::eq(a, b));
                    assert!((2..=cap).contains(&a.current_num_threads()));
                }
                (None, None) => assert_eq!(threads(kind), 1),
                _ => panic!("a pool is there or it is not"),
            }
        }
    }

    #[test]
    fn the_inline_rule_takes_both_few_documents_and_few_bytes() {
        assert!(inline(0, 0));
        assert!(inline(INLINE_DOCS, INLINE_BYTES));
        assert!(!inline(INLINE_DOCS + 1, 0));
        assert!(!inline(1, INLINE_BYTES + 1));
        assert!(!inline(INLINE_DOCS + 1, INLINE_BYTES + 1));
    }

    #[test]
    fn small_batches_stay_on_the_caller_and_keep_order() {
        let caller = std::thread::current().id();
        for kind in [Kind::Files, Kind::Reads, Kind::Stats] {
            for len in [0usize, 1, 4, 5, 40] {
                let items: Vec<usize> = (0..len).collect();
                let want: Vec<usize> = items.iter().map(|i| i * 3).collect();
                let on_caller = |i: usize| {
                    if len <= 4 {
                        assert_eq!(std::thread::current().id(), caller);
                    }
                    i * 3
                };
                assert_eq!(map(kind, &items, 4, |&i| on_caller(i)), want);
            }
        }
    }

    #[test]
    fn a_panic_reaches_the_caller_and_the_pool_stays_usable() {
        let caught = std::panic::catch_unwind(|| {
            run(Kind::Files, || {
                (0..16usize)
                    .into_par_iter()
                    .map(|i| assert!(i != 7, "boom"))
                    .collect::<Vec<_>>()
            })
        });
        assert!(caught.is_err());
        assert_eq!(run(Kind::Files, || 42), 42);
    }
}
