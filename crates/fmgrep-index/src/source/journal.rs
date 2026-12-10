//! What changed since the last search, so a load re-checks only that. A
//! search keeps a record in the user's cache directory, one per tree and
//! index: the baseline (the paths that may differ from the index) and a
//! watchman token, with the daemon's socket and watch. A later search asks
//! watchman what changed since the token (the token question), adds the
//! answer to the baseline, re-checks those paths, and saves the new
//! baseline with a newer token. A search that cannot use a record finds
//! the daemon (its client starts one when none runs), asks it to watch the
//! tree when no watch covers it,
//! takes a token and checks every file (the stat pass). The index only
//! asks watchman to watch the tree once its walk has listed the files,
//! without waiting for the crawl; it records no watchman state, and a
//! search writes nothing into it. When watchman cannot answer, the search
//! checks every file and says why, once per process.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::cache::{self, Cache, CommitRecord, IndexRecord, Inputs};
use crate::diagnostic::Diagnostic;

pub use fmgrep_watchman::Token;
#[cfg(unix)]
use fmgrep_watchman::Watchman;

/// Below this many docs the stat pass beats asking.
const MIN_DOCS: usize = 50_000;

/// `watchman get-sockname`, a process start: 2-10 ms with a daemon or
/// without one (`--no-spawn`), more when the client starts the daemon, and
/// up to this when a daemon hangs.
const FIND_WAIT: Duration = Duration::from_millis(500);
/// A load's token and question, small next to the stat pass it would
/// spare; also what `index` gives watchman to take its request to watch
/// the tree.
const ASK_WAIT: Duration = Duration::from_millis(100);
/// A search through a server's token and question: they spare a git
/// status of the checkout, which takes far longer on a large one.
const CHECKOUT_WAIT: Duration = Duration::from_millis(500);

/// The fewest docs at which a load asks watchman; under test, never
/// unless a test sets it.
fn ask_from() -> Option<usize> {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::hooks::environment() {
        return crate::hooks::ASK_FROM.get();
    }
    Some(MIN_DOCS)
}

/// Whether a load of `docs` docs asks watchman.
pub fn due(docs: usize) -> bool {
    ask_from().is_some_and(|from| docs >= from)
}

/// Why a load that is not [`due`] checks every file.
pub fn not_due() -> String {
    match ask_from() {
        Some(from) => format!("fewer than {from} files: checked every file"),
        None => "checked every file".to_owned(),
    }
}

/// Once the index walk of `root` has listed `files` files, before it reads
/// them, where a search of as many docs would ask watchman: have watchman
/// watch the tree, waiting at most [`ASK_WAIT`] for its reply, which comes
/// only once its crawl ends; the watch stays, and watchman crawls the tree
/// while the index reads it. Takes no token, and asks nothing where no
/// search asks: on a network filesystem, or when the filesystem cannot
/// be told. Why not, or that the crawl goes on, only under `--verbose`.
pub fn request_watch(root: &Path, files: usize) {
    if !due(files) {
        return;
    }
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let asked = local(&root).and_then(|()| {
        #[cfg(unix)]
        return find(ASK_WAIT).and_then(|w| w.watch(&root).map(drop));
        #[cfg(not(unix))]
        return Err("no change source on this platform".to_owned());
    });
    if let Err(why) = asked
        && crate::verbose::verbose()
    {
        crate::eprintln_whole!("note: {why}");
    }
}

/// Re-checking a path that watchman reported costs about 7 µs, the stat pass
/// about 1 µs a doc: past this many reported paths the stat pass is cheaper.
/// Never below 64, where either costs microseconds.
pub fn reported_cap(docs: usize) -> usize {
    (docs / 8).max(64)
}

/// The index a record is of: its canonical directory, and when it began.
#[derive(Clone, Debug)]
pub struct Index {
    pub dir: PathBuf,
    pub started_ns: i64,
}

/// The socket in `$WATCHMAN_SOCK`, when it is set; tests read the one
/// their thread gives.
#[cfg(unix)]
fn given() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::hooks::environment() {
        return crate::hooks::WATCHMAN.with_borrow(Clone::clone);
    }
    std::env::var_os("WATCHMAN_SOCK").map(PathBuf::from)
}

/// [`given`], else the socket that `watchman get-sockname` gives within
/// [`FIND_WAIT`]; calls get `budget` after that. Tests run only the program
/// they are given.
#[cfg(unix)]
fn find(budget: Duration) -> Result<Watchman, String> {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::hooks::environment() {
        let program = crate::hooks::WATCHMAN_PROGRAM.with_borrow(Clone::clone);
        return Watchman::find(given(), &program, FIND_WAIT, budget);
    }
    let program = PathBuf::from("watchman");
    Watchman::find(given(), &program, FIND_WAIT, budget)
}

/// Whether watchman sees every change under canonical `root`; if not, why:
/// it is on a network filesystem, or the filesystem cannot be told, so that
/// is not known. Tests give the filesystem's type, or none.
#[cfg(unix)]
fn local(root: &Path) -> Result<(), String> {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::hooks::environment() {
        let fs = crate::hooks::FILESYSTEM
            .with_borrow(Clone::clone)
            .transpose()?;
        return fmgrep_watchman::fs::check(fs.as_deref(), root);
    }
    let fs = fmgrep_watchman::fs::type_of(root)?;
    fmgrep_watchman::fs::check(fs.as_deref(), root)
}

#[cfg(not(unix))]
fn local(_: &Path) -> Result<(), String> {
    Ok(())
}

/// What a load learned before it re-checks anything.
#[derive(Debug, Default)]
pub struct Asked {
    /// Taken now, for the record written once the search answered. For a
    /// server whose daemon is late, the record's: every file is checked
    /// after it was taken, so the next query can ask since it.
    pub token: Option<Token>,
    /// The saved clock could not answer. Checkpoint the replacement even
    /// when a full recheck found the same baseline.
    pub refresh: bool,
    /// What may differ, unsorted; `None`: check every file.
    pub paths: Option<Vec<String>>,
    /// Why watchman could not answer, as stderr says it.
    pub why: Option<String>,
    /// Why watchman cannot be used at all, when a later ask would fail as
    /// well (not installed, no daemon on `WATCHMAN_SOCK`, a network
    /// filesystem); set instead of `why` when the caller refuses on it.
    pub lasting: Option<String>,
}

/// What a server learned before one query.
#[derive(Debug, Default)]
pub struct Again {
    /// Taken now: the next query asks since it.
    pub token: Option<Token>,
    /// Without a new token: whether the last one may answer later.
    pub keep: bool,
    /// What changed since the last token, unsorted; `None`: check every file.
    pub paths: Option<Vec<String>>,
    /// Why every file is checked, as stderr says it.
    pub why: Option<String>,
}

/// `$XDG_CACHE_HOME/fmgrep`, else `$HOME/.cache/fmgrep`; tests use only
/// the directory they are given.
fn cache_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if !crate::hooks::environment() {
        return crate::hooks::CACHE.with_borrow(Clone::clone);
    }
    {
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        let xdg = var("XDG_CACHE_HOME").filter(|p| p.is_absolute());
        let home = var("HOME").filter(|p| p.is_absolute());
        Some(
            xdg.or_else(|| home.map(|h| h.join(".cache")))?
                .join("fmgrep"),
        )
    }
}

/// The start of an FNV-1a hash, 64 bits.
pub const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a, 64 bits, of `bytes` after those that gave `hash` (start at
/// [`FNV_BASIS`]): stable across builds, so a record keeps its name.
pub fn fnv_with(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn fnv(bytes: &[u8]) -> u64 {
    fnv_with(FNV_BASIS, bytes)
}

/// The cache file of canonical tree `root`:
/// `<cache>/<basename of root>-<16 hex>.bin`.
fn path(root: &str) -> Option<PathBuf> {
    let base = Path::new(root).file_name().and_then(|n| n.to_str());
    let hash = fnv(root.as_bytes());
    Some(cache_dir()?.join(format!("{}-{hash:016x}.bin", base.unwrap_or("root"))))
}

/// The cache of the tree at `root`, or why there is none to use.
fn load(root: &str) -> Result<Cache, String> {
    Cache::read(&path(root).ok_or("no cache directory")?, root)
}

/// Change the cache file of the tree at `root` by `change`, which says
/// whether it changed anything: the file is written only then. Where it
/// is, or the warning of why it could not be written; `what` is what
/// the warning says was not saved.
fn store(
    root: &str,
    what: &str,
    change: impl FnOnce(&mut Cache) -> bool,
) -> Result<PathBuf, String> {
    let Some(path) = path(root) else {
        return Err(cannot_save(format_args!(
            "{what} (no cache directory: set XDG_CACHE_HOME or HOME)"
        )));
    };
    match cache::update(&path, root, change) {
        Ok(_) => Ok(path),
        Err(e) => Err(cannot_save(format_args!("{} ({e})", path.display()))),
    }
}

/// What a record's baseline differs from: a served commit.
pub struct Of(String);

impl Of {
    /// A checkout's record against served commit `id`: the file keeps one
    /// per commit, so that searches through servers of two commits keep
    /// two.
    pub fn commit(id: &str) -> Self {
        Self(id.to_owned())
    }
}

/// Seconds since the epoch.
fn now() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

/// The record of the local index build `index` in the cache of the tree at
/// `root`, or why there is none to use.
fn index_record(root: &str, index: &Index) -> Result<IndexRecord, String> {
    let dir = index.dir.to_str().ok_or("the index path is not UTF-8")?;
    match load(root)?.indexes.into_iter().find(|i| i.dir == dir) {
        Some(r) if r.started_ns == index.started_ns => Ok(r),
        Some(_) => {
            let file = path(root).unwrap_or_default();
            let said = format!("{} was written for another index build", file.display());
            Err(said)
        }
        None => Err("no record of an earlier search".to_owned()),
    }
}

/// What a cache file that does not exist says: not damage.
const NO_RECORD: &str = "no record of an earlier search";

/// The files that a search has said it cannot use, by what [`load`] said of
/// them: the search says it once.
static SAID_DAMAGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `why` a cache file cannot be used, or that there is no record when it
/// is a file that a search already said it cannot use.
fn unsaid_damage(why: String) -> String {
    let said = SAID_DAMAGED.lock().unwrap_or_else(|e| e.into_inner());
    match said.contains(&why) {
        true => NO_RECORD.to_owned(),
        false => why,
    }
}

/// The record against `of` in the cache of the tree at `root`, and the
/// inputs it rests on, or why there is none to use.
fn commit_record(root: &str, of: &Of) -> Result<(CommitRecord, Inputs), String> {
    let cache = load(root).map_err(unsaid_damage)?;
    let record = (cache.commits.into_iter().find(|c| c.id == of.0)).ok_or(NO_RECORD)?;
    let inputs = record.inputs.clone();
    Ok((record, inputs))
}

/// What the pin of a checkout and a server says.
#[derive(Debug, PartialEq)]
pub enum Pinned {
    /// The served commit of the last status.
    Commit(String),
    /// No pin.
    Missing,
    /// A pin that cannot be used, and why.
    Damaged(String),
}

/// The pin of the checkout at canonical `root` and the server at `addr`: the
/// served commit of the last status that a search through the server asked
/// for, a full git commit id. The next search pins its query to it and
/// asks for no status. A cache that cannot be used has no pin, and the file
/// that exists and cannot be used is damaged, and why; a pin that
/// `full_id` refuses is not used.
pub fn pinned(root: &Path, addr: &str, full_id: fn(&str) -> bool) -> Pinned {
    let cache = match root.to_str().map(load) {
        None => return Pinned::Missing,
        Some(Err(why)) if why == NO_RECORD => return Pinned::Missing,
        Some(Err(why)) => {
            let mut said = SAID_DAMAGED.lock().unwrap_or_else(|e| e.into_inner());
            said.push(why.clone());
            return Pinned::Damaged(why);
        }
        Some(Ok(cache)) => cache,
    };
    match cache.pins.iter().find(|(server, _)| server == addr) {
        None => Pinned::Missing,
        Some((_, commit)) if full_id(commit) => Pinned::Commit(commit.clone()),
        Some(_) => Pinned::Damaged("the pin is malformed: not a git commit id".to_owned()),
    }
}

/// Pin `commit` for the checkout at canonical `root` and the server at
/// `addr`; with none, remove the pin. The warning of why it could not.
pub fn pin(root: &Path, addr: &str, commit: Option<&str>) -> Result<(), String> {
    let Some(root) = root.to_str() else {
        return Err(cannot_save(format_args!(
            "the pin (the checkout's path is not UTF-8)"
        )));
    };
    store(root, "the pin", |cache| cache.pin(addr, commit)).map(drop)
}

/// What may differ under canonical `root` from `index`, of `docs` docs, and
/// a token for the record; why watchman cannot say goes to `left_out`, worded
/// for a server's queries if `served`, unless `served` and the cause
/// lasts: then it is returned, for the server to refuse. On a network
/// filesystem, or when the filesystem cannot be told, there is no token,
/// so no record either.
pub fn ask(
    root: &Path,
    index: &Index,
    docs: usize,
    served: bool,
    left_out: &mut Vec<Diagnostic>,
) -> Asked {
    let fail = |why: String, lasting: bool, out: &mut Vec<Diagnostic>| match lasting && served {
        true => Asked {
            lasting: Some(why),
            ..Asked::default()
        },
        false => Asked {
            why: Some(cannot_answer(&why, out)),
            ..Asked::default()
        },
    };
    let root_str = match unaskable(root) {
        Err(why) => return fail(why, true, left_out),
        Ok(root_str) => root_str,
    };
    #[cfg(unix)]
    {
        let record = index_record(root_str, index);
        let refresh = record.as_ref().is_ok_and(|r| r.baseline.is_some());
        let (why, taken) = match record.and_then(|r| same_socket(&r.token).map(|()| r)) {
            Ok(record) => {
                let sock = record.token.sock.clone().into();
                let w = Watchman::at(sock, ASK_WAIT).served(served);
                match later(&w, &record, root, docs, left_out) {
                    Ok(asked) => return asked,
                    Err((why, _)) if w.late() => {
                        let kept = served.then(|| record.token.clone());
                        return Asked {
                            token: kept,
                            why: Some(cannot_answer(&why, left_out)),
                            ..Asked::default()
                        };
                    }
                    // A poisoned daemon is no use: do not find it again.
                    Err((why, _)) if w.fatal() => return fail(why, true, left_out),
                    Err(not_used) => not_used,
                }
            }
            Err(why) => (why, None),
        };
        match first(root, taken, served) {
            Ok(token) => {
                left_out.push(Diagnostic::Check(once(&why, served)));
                Asked {
                    token: Some(token),
                    refresh,
                    ..Asked::default()
                }
            }
            Err((why, late)) => fail(why, !late, left_out),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (root_str, index, docs);
        unreachable!("unaskable refuses every root here")
    }
}

/// Canonical `root` as UTF-8, or why watchman cannot answer for it at all.
fn unaskable(root: &Path) -> Result<&str, String> {
    if !cfg!(unix) {
        return Err("watchman is not supported on this platform".to_owned());
    }
    let root_str = root.to_str().ok_or("the tree's path is not UTF-8")?;
    local(root)?;
    Ok(root_str)
}

/// Before a served query on canonical `root`: what changed since `last`,
/// the token taken for the query before, and a new token from the same
/// query. Without
/// `last`, or when its daemon is gone, the daemon is found again and a
/// first token taken; every file is checked then. A late daemon keeps
/// `last`. Nothing is printed.
pub fn again(root: &Path, last: Option<&Token>) -> Again {
    if let Err(why) = unaskable(root) {
        return Again {
            why: Some(cannot(&why)),
            ..Again::default()
        };
    }
    #[cfg(unix)]
    {
        let Some(last) = last else {
            return renew(root, "no token from an earlier query");
        };
        let w = Watchman::at(last.sock.clone().into(), ASK_WAIT).served(true);
        match warm(&w, last, root, None) {
            Ok((token, paths)) => Again {
                token: Some(token),
                keep: false,
                paths: Some(paths),
                why: None,
            },
            Err((why, _)) if w.late() || w.fatal() => Again {
                keep: true,
                why: Some(cannot(&why)),
                ..Again::default()
            },
            Err((why, Some(token))) => Again {
                token: Some(token),
                why: Some(once(&why, true)),
                ..Again::default()
            },
            Err((why, None)) => renew(root, &why),
        }
    }
    #[cfg(not(unix))]
    unreachable!("unaskable refuses every root here: {last:?}")
}

/// A server's first token, or one from the daemon found again because
/// the last token cannot answer, for reason `why`.
#[cfg(unix)]
fn renew(root: &Path, why: &str) -> Again {
    match find(ASK_WAIT).and_then(|w| w.served(true).mark(root)) {
        Ok(token) => Again {
            token: Some(token),
            why: Some(once(why, true)),
            ..Again::default()
        },
        Err(why) => Again {
            why: Some(cannot(&why)),
            ..Again::default()
        },
    }
}

/// An error unless `WATCHMAN_SOCK` gives the socket of `token`, when it
/// gives one: the variable chooses the daemon.
#[cfg(unix)]
fn same_socket(token: &Token) -> Result<(), String> {
    match given() {
        Some(sock) if sock != Path::new(&token.sock) => Err(format!(
            "WATCHMAN_SOCK is {}, and the record keeps {}",
            sock.display(),
            token.sock
        )),
        _ => Ok(()),
    }
}

/// A search with `record`: the token question, which gives a newer token
/// too, plus the baseline; or why not, with a token taken instead.
#[cfg(unix)]
fn later(
    w: &Watchman,
    record: &IndexRecord,
    root: &Path,
    docs: usize,
    left_out: &mut Vec<Diagnostic>,
) -> Result<Asked, (String, Option<Token>)> {
    let Some(baseline) = &record.baseline else {
        let token = w.mark(root).map_err(|why| (why, None))?;
        left_out.push(Diagnostic::Check(over(reported_cap(docs))));
        return Ok(Asked {
            token: Some(token),
            ..Asked::default()
        });
    };
    let (token, mut paths) = warm(w, &record.token, root, None)?;
    paths.extend(baseline.iter().cloned());
    Ok(Asked {
        token: Some(token),
        // A path that watchman named and the baseline lacks (ignored build
        // output, a file made and removed) is named again by every search
        // since the old token: save the new one.
        refresh: paths.iter().any(|p| baseline.binary_search(p).is_err()),
        paths: Some(paths),
        ..Asked::default()
    })
}

/// The token question: a newer token, and what changed since `last`. When
/// watchman cannot answer it but is there (a restart, a watch gone), a token
/// taken instead goes with the reason; a late daemon gives none.
#[cfg(unix)]
fn warm(
    w: &Watchman,
    last: &Token,
    root: &Path,
    exclude: Option<&serde_json::Value>,
) -> Result<(Token, Vec<String>), (String, Option<Token>)> {
    match w.warm(last, root, exclude) {
        Ok(asked) => Ok(asked),
        Err(why) if w.late() || w.fatal() => Err((why, None)),
        Err(why) => match w.mark(root) {
            Ok(token) => Err((why, Some(token))),
            Err(mark_why) if w.late() || w.fatal() => Err((mark_why, None)),
            Err(_) => Err((why, None)),
        },
    }
}

/// For a search that cannot use a record: find the daemon and take a
/// token, unless one was `taken` just now; every file is checked. Else
/// why not, worded for a server's queries if `served`, and whether
/// watchman may answer later.
#[cfg(unix)]
fn first(root: &Path, taken: Option<Token>, served: bool) -> Result<Token, (String, bool)> {
    match taken {
        Some(token) => Ok(token),
        None => match find(ASK_WAIT) {
            Ok(w) => {
                let w = w.served(served);
                w.mark(root).map_err(|why| (why, w.late()))
            }
            Err(why) => {
                let late = fmgrep_watchman::late_find(&why);
                Err((why, late))
            }
        },
    }
}

/// Save `token` and `baseline` (ascending, deduped) as what differs from
/// `index` under canonical `root` at it, after the search answered: the
/// cache file's path, once written, or the warning of why not.
pub fn save(
    root: &Path,
    index: &Index,
    token: Token,
    baseline: Vec<String>,
    cap: usize,
    refresh: bool,
) -> Result<PathBuf, String> {
    let (Some(root), Some(dir)) = (root.to_str(), index.dir.to_str()) else {
        return Err(cannot_save(format_args!(
            "the record (the index path is not UTF-8)"
        )));
    };
    let record = IndexRecord {
        dir: dir.to_owned(),
        started_ns: index.started_ns,
        token,
        at: now(),
        baseline: (baseline.len() <= cap).then_some(baseline),
    };
    store(root, "the watchman token", |cache| {
        cache.put_index(record, refresh)
    })
}

/// What a search through a server learned of its checkout from its record
/// and watchman, before it asks git anything.
pub enum Remembered {
    /// A token taken now; the record's baseline and inputs; and the paths
    /// under the root that changed since the record's token, unsorted.
    Since {
        token: Token,
        baseline: Vec<String>,
        inputs: Box<Inputs>,
        changed: Vec<String>,
    },
    /// A token taken now, and why there is no baseline to build on.
    Fresh { token: Token, why: String },
    /// Why watchman cannot say what changed.
    Cannot(String),
}

/// The record of the checkout at canonical `root` against `of`, and what
/// watchman says changed since it; at any checkout size. Once watchman
/// answers, the note of [`unsaid`] goes.
pub fn remembered(root: &Path, of: &Of) -> Remembered {
    let found = look(root, of);
    if !matches!(found, Remembered::Cannot(_)) {
        forget(root);
    }
    found
}

/// The paths below canonical `root` of every ignore file held in watchman's
/// memory, or `None` when watchman cannot answer.
pub fn ignore_files(root: &Path, token: &Token) -> Option<Vec<String>> {
    #[cfg(unix)]
    return Watchman::at(token.sock.clone().into(), CHECKOUT_WAIT).ignore_files(token, root);
    #[cfg(not(unix))]
    {
        let _ = (root, token);
        None
    }
}

/// [`remembered`], before the note goes.
fn look(root: &Path, of: &Of) -> Remembered {
    let root_str = match unaskable(root) {
        Err(why) => return Remembered::Cannot(why),
        Ok(root_str) => root_str,
    };
    #[cfg(unix)]
    {
        let found =
            commit_record(root_str, of).and_then(|(r, i)| same_socket(&r.token).map(|()| (r, i)));
        let why = match found {
            Ok((record, inputs)) => {
                let w = Watchman::at(record.token.sock.clone().into(), CHECKOUT_WAIT);
                let terms = inputs.prune.as_deref();
                let exclude = terms.and_then(fmgrep_watchman::prune::exclude);
                match warm(&w, &record.token, root, exclude.as_ref()) {
                    Ok((token, changed)) => {
                        return Remembered::Since {
                            token,
                            baseline: record.baseline,
                            inputs: Box::new(inputs),
                            changed,
                        };
                    }
                    Err((why, Some(token))) => return Remembered::Fresh { token, why },
                    Err((why, None)) if w.fatal() || w.late() => return Remembered::Cannot(why),
                    Err((why, None)) => why,
                }
            }
            Err(why) => why,
        };
        match find(CHECKOUT_WAIT).and_then(|w| w.mark(root)) {
            Ok(token) => Remembered::Fresh { token, why },
            Err(why) => Remembered::Cannot(why),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (root_str, of);
        unreachable!("unaskable refuses every root here")
    }
}

/// For a search of the checkout at canonical `root` against `of` that
/// cannot ask watchman, for reason `why`: `None` when the last such
/// search already said this, for this commit; else what to run once it
/// has said it, which keeps the note. A note that cannot be used is not
/// kept; one that cannot be written is not kept, and the next search says it
/// again.
pub fn unsaid(root: &Path, of: &Of, why: &str) -> Option<Box<dyn FnOnce()>> {
    let Some(root) = root.to_str().map(str::to_owned) else {
        return Some(Box::new(|| {}));
    };
    let said = (of.0.clone(), why.to_owned());
    if load(&root).is_ok_and(|cache| cache.said.as_ref() == Some(&said)) {
        return None;
    }
    Some(Box::new(move || {
        let _ = store(&root, "the note", |cache| cache.say(Some(said)));
    }))
}

/// Drop the note of the checkout at canonical `root`: watchman answered, so
/// the next time it cannot is news.
fn forget(root: &Path) {
    if let Some(root) = root.to_str() {
        let _ = store(root, "the note", |cache| cache.say(None));
    }
}

/// Whether the checkout at canonical `root` keeps a record against `of`:
/// one was saved after git compared them.
pub fn recorded(root: &Path, of: &Of) -> bool {
    let cache = root.to_str().map(load);
    matches!(cache, Some(Ok(c)) if c.commit(&of.0).is_some())
}

/// The cache file of the checkout at canonical `root`, whether it exists
/// or not.
pub fn record_path(root: &Path) -> Option<PathBuf> {
    path(root.to_str()?)
}

/// Save `token`, `baseline` (ascending) and `inputs` as what differs from
/// `of` in the checkout at canonical `root`; the warning of why it could not.
pub fn remember(
    root: &Path,
    of: &Of,
    token: Token,
    baseline: Vec<String>,
    inputs: Inputs,
    refresh: bool,
) -> Result<(), String> {
    let Some(root) = root.to_str() else {
        return Err(cannot_save(format_args!(
            "the record (the checkout's path is not UTF-8)"
        )));
    };
    let record = CommitRecord {
        inputs: Inputs::default(),
        id: of.0.clone(),
        token,
        at: now(),
        baseline,
    };
    store(root, "the record", |cache| {
        cache.put_commit(record, inputs, refresh)
    })
    .map(drop)
}

/// What a server prints once watchman answers after a warning.
pub const ANSWERS_AGAIN: &str = "each query re-checks only what watchman reports again";

pub fn cannot(why: &str) -> String {
    format!("watchman cannot say what changed ({why}); checked every file")
}

/// Every file was checked once, for reason `why`, and a token taken: later
/// searches ask watchman, or a server's next query if `served`.
fn once(why: &str, served: bool) -> String {
    let next = match served {
        true => "the next query asks watchman",
        false => "later searches ask watchman",
    };
    format!("checked every file once ({why}); {next}")
}

/// No usable answer from watchman on a tree worth asking about: the line,
/// added to `out` and returned for a server to compare.
fn cannot_answer(why: &str, out: &mut Vec<Diagnostic>) -> String {
    let line = cannot(why);
    out.push(Diagnostic::Check(line.clone()));
    line
}

/// The record could not be written: the line.
fn cannot_save(what: std::fmt::Arguments<'_>) -> String {
    format!("cannot save {what}; the next search checks again")
}

/// More paths may differ than re-checking them beats the stat pass: the line.
pub fn over(cap: usize) -> String {
    format!("more than {cap} paths may differ from the index; checked every file (re-run index)")
}

/// A server's query after more than `cap` paths changed: the line.
pub fn over_since(cap: usize) -> String {
    format!("more than {cap} paths changed since the last query; checked every file")
}

#[cfg(test)]
mod tests;
