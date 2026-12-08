//! What the tests of a search set on their thread: watchman's socket and
//! program, the cache directory, shard sizes and the AND cost rule. A
//! program calls [`use_environment`] first; until then, built for tests, a
//! search reaches only the watchman a test gives it.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
#[cfg(any(test, feature = "test-support"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Arc, Mutex};

static ENVIRONMENT: AtomicBool = AtomicBool::new(false);

/// Searches read `$WATCHMAN_SOCK`, run `watchman` and use the cache
/// directory, as a program does, whatever this thread's hooks say.
pub fn use_environment() {
    ENVIRONMENT.store(true, Ordering::Relaxed);
}

/// Whether [`use_environment`] was called.
pub fn environment() -> bool {
    ENVIRONMENT.load(Ordering::Relaxed)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Searches on this thread count nothing and demote nothing.
    pub static NO_DEMOTION: Cell<bool> = const { Cell::new(false) };
    /// The AND cost rule's read band `(min_us, max_us)` on this thread.
    pub static BAND: Cell<Option<(f64, f64)>> = const { Cell::new(None) };
    /// `FMGREP_SHARD_BYTES` for indexes built on this thread, over the env.
    pub static SHARD_BYTES: Cell<Option<u64>> = const { Cell::new(None) };
    /// Loads on this thread of at least this many docs ask watchman; none
    /// when `None`.
    pub static ASK_FROM: Cell<Option<usize>> = const { Cell::new(None) };
    /// The watchman socket found on this thread; none when `None`, so tests
    /// reach only a daemon they started.
    pub static WATCHMAN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// The watchman client run on this thread when no socket is given: a
    /// path where none is, unless a test puts a stand-in there.
    pub static WATCHMAN_PROGRAM: std::cell::RefCell<PathBuf> =
        std::cell::RefCell::new(PathBuf::from("/nonexistent/watchman"));
    /// The type of the filesystem that searches on this thread find their
    /// tree on, or why it cannot be told; none when `None`, so no check is
    /// made.
    pub static FILESYSTEM: std::cell::RefCell<Option<Result<String, String>>> =
        const { std::cell::RefCell::new(None) };
    /// The cache directory of searches on this thread; none when `None`.
    pub static CACHE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// The warnings given by this thread's searches, every one.
    pub static NOTES: std::cell::RefCell<Arc<Mutex<Vec<String>>>> = std::cell::RefCell::default();
    /// The wall time, µs, this thread's fold walks report over the clock's.
    pub static WALK_US: Cell<Option<u64>> = const { Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
/// This thread's watchman hooks, for a thread a load spawns.
pub struct Hooks {
    ask_from: Option<usize>,
    watchman: Option<PathBuf>,
    program: PathBuf,
    filesystem: Option<Result<String, String>>,
    cache: Option<PathBuf>,
    notes: Arc<Mutex<Vec<String>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Hooks {
    pub fn here() -> Self {
        Self {
            ask_from: ASK_FROM.get(),
            watchman: WATCHMAN.with_borrow(Clone::clone),
            program: WATCHMAN_PROGRAM.with_borrow(Clone::clone),
            filesystem: FILESYSTEM.with_borrow(Clone::clone),
            cache: CACHE.with_borrow(Clone::clone),
            notes: NOTES.with_borrow(Arc::clone),
        }
    }

    pub fn apply(self) {
        ASK_FROM.set(self.ask_from);
        WATCHMAN.set(self.watchman);
        WATCHMAN_PROGRAM.set(self.program);
        FILESYSTEM.set(self.filesystem);
        CACHE.set(self.cache);
        NOTES.set(self.notes);
    }
}
