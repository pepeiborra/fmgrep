//! One cache file per tree, in the user's cache directory: what the last
//! searches of the tree learned, so the next one skips git runs and the
//! stat pass. It holds the baseline of each checkout and served commit
//! and of each local index build (the paths that may differ), with the
//! watchman token of each; for each served commit, the [`Inputs`] its
//! baseline rests on; the commit that a server last pinned; and a note of a
//! warning already said.
//!
//! The file is binary: [`MAGIC`], a version, the root of the tree, the
//! fields in order, and a checksum of all of it. A file that is
//! truncated, changed, of another version or of another tree is not
//! used: it is as if there were none, and the next write replaces it. A
//! write goes to a temporary file with a name of its own and a rename, so
//! that a crash leaves the old file or the new one, and so that two
//! hosts on one network filesystem never write one temporary file. It
//! takes no lock: two searches that write at once keep the change of one,
//! which costs the other a git run.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use fmgrep_watchman::Token;

use super::journal::{FNV_BASIS, fnv_with};

/// The first bytes of the file.
const MAGIC: &[u8; 8] = b"fmcache\0";
/// The layout: raise it when it changes.
const VERSION: u32 = 1;
/// Served commits that keep a baseline: those of eight servers.
const MAX_COMMITS: usize = 8;
/// Local index builds that keep one.
const MAX_INDEXES: usize = 2;
/// Servers that keep a pin.
const MAX_PINS: usize = 8;
/// Seconds that a token is left as it is when a search learns nothing new:
/// well inside the 12 hours after which watchman forgets what changed.
const MAX_AGE: u64 = 3600;

/// What git's answer depends on besides the commit: while it stays the
/// same, a baseline may grow with the paths that watchman reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inputs {
    /// The files in the git directory that decide what git status says,
    /// and the config files that git reads.
    pub git: Vec<String>,
    /// Each of them, and the ignore and attributes files around the tree,
    /// with its size and mtime when it exists.
    pub stamps: Vec<(String, Option<(u64, i64)>)>,
    /// The variables that choose git's config files, and their values.
    pub env: Vec<(String, Option<String>)>,
    /// The path of the index, one of `git`.
    pub index: String,
    /// The paths of HEAD, the packed refs and the ref HEAD is on, which
    /// may move with no new ask.
    pub moves: Vec<String>,
    /// The digest of the tracked entries that decide whether git refuses.
    pub entries: String,
    /// The digest of git's settings.
    pub settings: String,
    /// The ignore rules of the tree as watchman terms, when all of them
    /// translate (see [`fmgrep_watchman::prune`]).
    pub prune: Option<Vec<String>>,
}

/// What differs between a checkout and a served commit.
#[derive(Clone, Debug, PartialEq)]
pub struct CommitRecord {
    /// What git's answer rested on when the baseline was taken.
    pub inputs: Inputs,
    /// The served commit, a full git commit id.
    pub id: String,
    pub token: Token,
    /// When the token was taken, in seconds since the epoch.
    pub at: u64,
    /// Ascending root-relative paths that may differ from the commit.
    pub baseline: Vec<String>,
}

/// What may differ between a tree and the index built from it.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexRecord {
    /// The index directory, canonical.
    pub dir: String,
    /// When the build began.
    pub started_ns: i64,
    pub token: Token,
    /// When the token was taken, in seconds since the epoch.
    pub at: u64,
    /// Ascending root-relative paths; [`None`] when more than the cap differ.
    pub baseline: Option<Vec<String>>,
}

/// The contents of the file of one tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cache {
    /// Newest first.
    pub commits: Vec<CommitRecord>,
    /// Newest first.
    pub indexes: Vec<IndexRecord>,
    /// [`(server, commit)`], newest first: the served commit of the last
    /// status that a search through the server asked for.
    pub pins: Vec<(String, String)>,
    /// [`(commit, why)`]: a search against the commit that could not ask
    /// watchman, and said so.
    pub said: Option<(String, String)>,
}

/// Whether the token taken at `at` only moves the clock of one taken at
/// `old_at`: the same daemon, watch and clock epoch (a watchman clock is
/// `c:<start time>:<pid>:<root number>:<tick>`: a restart or a new watch
/// of the tree changes what precedes the tick, and the old token is then
/// of no use), and within [`MAX_AGE`] of it, in either direction (the clock
/// of the machine may have been set back). A later search then asks
/// watchman since the older token, and gets what the baseline holds, and
/// the paths it already has.
fn later(old: &Token, old_at: u64, token: &Token, at: u64) -> bool {
    let epoch = |t: &Token| t.clock.rsplit_once(':').map(|(epoch, _)| epoch.to_owned());
    let place = |t: &Token| {
        (
            t.sock.clone(),
            t.watch.clone(),
            t.relative.clone(),
            epoch(t),
        )
    };
    place(old) == place(token) && old_at.abs_diff(at) <= MAX_AGE
}

/// Put [`new`] first in [`list`], in place of what [`same`] says it replaces,
/// and keep [`max`]; whether [`list`] changed.
fn front<T: PartialEq>(list: &mut Vec<T>, new: T, same: impl Fn(&T) -> bool, max: usize) -> bool {
    if list.first() == Some(&new)
        && list.len() <= max
        && list.iter().filter(|r| same(r)).count() == 1
    {
        return false;
    }
    list.retain(|r| !same(r));
    list.insert(0, new);
    list.truncate(max);
    true
}

impl Cache {
    /// The file at `path` of the tree at `root`, or why there is none to
    /// use, as a warning says it.
    pub fn read(path: &Path, root: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "no record of an earlier search".to_owned(),
            _ => format!("cannot read {} ({e})", path.display()),
        })?;
        Self::decode(&bytes, root).map_err(|why| format!("{} {why}", path.display()))
    }

    /// The record of served commit `id`.
    pub fn commit(&self, id: &str) -> Option<&CommitRecord> {
        self.commits.iter().find(|c| c.id == id)
    }

    /// The record of the build of the index at `dir`.
    pub fn index(&self, dir: &str) -> Option<&IndexRecord> {
        self.indexes.iter().find(|i| i.dir == dir)
    }

    /// Keep `record` and the `inputs` it rests on. The records of the other
    /// commits keep the inputs they rested on: a server whose commit differs
    /// never ends the record of another. Whether anything changed: a record
    /// that only has a later token than the saved one, and the same inputs,
    /// changes nothing (see [`later`]), unless a full check had to replace a
    /// clock Watchman could not use, or the list is full and the record is not
    /// first: it is written to come first, or the next record of another
    /// commit would end it, the one in use.
    pub fn put_commit(&mut self, mut record: CommitRecord, inputs: Inputs, refresh: bool) -> bool {
        record.inputs = inputs;
        if !refresh
            && let Some(pos) = self.commits.iter().position(|c| c.id == record.id)
            && (pos == 0 || self.commits.len() < MAX_COMMITS)
            && let Some(old) = self.commits.get(pos)
            && old.inputs == record.inputs
            && old.baseline == record.baseline
            && later(&old.token, old.at, &record.token, record.at)
        {
            return false;
        }
        let id = record.id.clone();
        front(&mut self.commits, record, |c| c.id == id, MAX_COMMITS)
    }

    /// Keep `record`; whether anything changed, as for [`Self::put_commit`].
    pub fn put_index(&mut self, record: IndexRecord, refresh: bool) -> bool {
        if !refresh
            && let Some(pos) = self.indexes.iter().position(|i| i.dir == record.dir)
            && (pos == 0 || self.indexes.len() < MAX_INDEXES)
            && let Some(old) = self.indexes.get(pos)
            && old.started_ns == record.started_ns
            && old.baseline == record.baseline
            && later(&old.token, old.at, &record.token, record.at)
        {
            return false;
        }
        let dir = record.dir.clone();
        front(&mut self.indexes, record, |i| i.dir == dir, MAX_INDEXES)
    }

    /// Pin `commit` for `server`, or with none drop its pin; whether
    /// anything changed.
    pub fn pin(&mut self, server: &str, commit: Option<&str>) -> bool {
        let Some(commit) = commit else {
            let was = self.pins.len();
            self.pins.retain(|p| p.0 != server);
            return self.pins.len() != was;
        };
        let new = (server.to_owned(), commit.to_owned());
        front(&mut self.pins, new, |p| p.0 == server, MAX_PINS)
    }

    /// Keep `said` as the note; whether anything changed.
    pub fn say(&mut self, said: Option<(String, String)>) -> bool {
        std::mem::replace(&mut self.said, said.clone()) != said
    }

    /// The bytes of the file of the tree at `root`.
    pub fn encode(&self, root: &str) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        VERSION.put(&mut out);
        root.to_owned().put(&mut out);
        self.put(&mut out);
        let sum = fnv_with(FNV_BASIS, &out);
        sum.put(&mut out);
        out
    }

    /// The contents of a file of the tree at `root`, or what is wrong
    /// with it.
    pub fn decode(bytes: &[u8], root: &str) -> Result<Self, String> {
        let malformed = |why: &str| format!("is malformed ({why})");
        if !bytes.starts_with(MAGIC) {
            return Err(malformed("not an fmgrep cache file"));
        }
        let version = bytes.get(MAGIC.len()..MAGIC.len() + 4);
        if version != Some(&VERSION.to_le_bytes()[..]) {
            return Err(match version {
                Some(_) => "was written by another fmgrep version".to_owned(),
                None => malformed("truncated"),
            });
        }
        let Some((body, sum)) = bytes
            .split_last_chunk::<8>()
            .map(|(b, s)| (b, u64::from_le_bytes(*s)))
        else {
            return Err(malformed("truncated"));
        };
        if fnv_with(FNV_BASIS, body) != sum {
            return Err(malformed("the checksum differs"));
        }
        let mut r = Reader(&body[MAGIC.len() + 4..]);
        let found = String::get(&mut r).map_err(malformed)?;
        if found != root {
            return Err("was written for another tree".to_owned());
        }
        let cache = Self::get(&mut r).map_err(malformed)?;
        match r.0.is_empty() {
            true => Ok(cache),
            false => Err(malformed("trailing bytes")),
        }
    }
}

/// Apply `change` to the file at `path` of the tree at `root`, as it is
/// now (none, when it cannot be used), and write the result only when
/// `change` says it changed something. Whether it wrote.
pub fn update(
    path: &Path,
    root: &str,
    change: impl FnOnce(&mut Cache) -> bool,
) -> std::io::Result<bool> {
    let mut cache = Cache::read(path, root).unwrap_or_default();
    if !change(&mut cache) {
        return Ok(false);
    }
    write_atomic(path, &cache.encode(root)).map(|()| true)
}

/// [`bytes`] into `path` by a rename. The temporary file is named by the
/// process, the time and a count, so no two writers share one, whatever
/// their host or thread.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static WRITES: AtomicUsize = AtomicUsize::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = path.with_file_name(format!(".fmcache.{}.{now:x}.{n}", std::process::id()));
    let wrote = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&tmp, bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if wrote.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    wrote
}

/// What the file holds, as bytes.
trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(r: &mut Reader) -> Result<Self, &'static str>;
}

/// The bytes not yet read.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (head, rest) = self.0.split_at_checked(n).ok_or("truncated")?;
        self.0 = rest;
        Ok(head)
    }

    /// A length: each item takes a byte or more, so more than are left
    /// is no length.
    fn len(&mut self) -> Result<usize, &'static str> {
        let n = u32::get(self)? as usize;
        (n <= self.0.len()).then_some(n).ok_or("truncated")
    }
}

macro_rules! ints {
    ($($t:ty),*) => {$(
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) {
                out.extend(self.to_le_bytes());
            }
            fn get(r: &mut Reader) -> Result<Self, &'static str> {
                let bytes = r.take(size_of::<Self>())?;
                Ok(Self::from_le_bytes(bytes.try_into().expect("the size asked")))
            }
        }
    )*};
}
ints!(u32, u64, i64);

/// A struct as its fields, in order.
macro_rules! fields {
    ($t:ty { $($f:ident),* }) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) {
                $(self.$f.put(out);)*
            }
            fn get(r: &mut Reader) -> Result<Self, &'static str> {
                Ok(Self { $($f: Wire::get(r)?),* })
            }
        }
    };
}
fields!(Token {
    sock,
    watch,
    relative,
    clock
});
fields!(Inputs {
    git,
    stamps,
    env,
    index,
    moves,
    entries,
    settings,
    prune
});
fields!(CommitRecord {
    inputs,
    id,
    token,
    at,
    baseline
});
fields!(IndexRecord {
    dir,
    started_ns,
    token,
    at,
    baseline
});
fields!(Cache {
    commits,
    indexes,
    pins,
    said
});

impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) {
        (self.len() as u32).put(out);
        out.extend(self.as_bytes());
    }
    fn get(r: &mut Reader) -> Result<Self, &'static str> {
        let n = r.len()?;
        let bytes = r.take(n)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "not UTF-8")
    }
}

impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(self.is_some().into());
        if let Some(v) = self {
            v.put(out);
        }
    }
    fn get(r: &mut Reader) -> Result<Self, &'static str> {
        match r.take(1)?[0] {
            0 => Ok(None),
            1 => T::get(r).map(Some),
            _ => Err("not an option"),
        }
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        (self.len() as u32).put(out);
        self.iter().for_each(|v| v.put(out));
    }
    fn get(r: &mut Reader) -> Result<Self, &'static str> {
        (0..r.len()?).map(|_| T::get(r)).collect()
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
        self.1.put(out);
    }
    fn get(r: &mut Reader) -> Result<Self, &'static str> {
        Ok((A::get(r)?, B::get(r)?))
    }
}

#[cfg(test)]
mod tests;
