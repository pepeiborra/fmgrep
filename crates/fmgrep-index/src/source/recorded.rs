//! `dirs.stamps`: every directory the index walk listed, with its stamp, so
//! discovery at load lists only what changed; `ignores.stamps`: every ignore
//! input, so a load re-walks what an ignore file's change affects.
//!
//! Both are tables mapped where they lie and read one row at a time: an
//! 8-byte magic (`fmdirs\0\x02`, `fmigns\0\x02`), a u64 row count (`ignores`
//! adds a u64 count of always-checked rows), the rows, one u64 end per path
//! and the path text, which [`FileTable`] reads and checks one path at a
//! time. A row is `u64 len | i64 mtime_ns`, and in `dirs.stamps` a `u32` index
//! of the row of its parent directory ([`NO_PARENT`] for the root). Paths
//! ascend; `dirs.stamps` starts with the root `""`. A stamp no stat can vouch
//! for is written [`UNKNOWN`], an absent file [`ABSENT`].
//!
//! `ignores.stamps` holds two ascending runs: first the rows a load checks
//! whatever watchman says (an ignore file outside the tree, in its root, a
//! `.git/info/exclude`, a symlink, a global excludes file given as a relative
//! path (`conf/ignore`), or one whose stamp is [`UNKNOWN`]), then the rest,
//! which a load checks when watchman reports them.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::Stamp;
use crate::manifest::{FileTable, Store};
use crate::walk::{Root, WalkNotes};

use super::parallel;

const DIRS_STAMPS: &str = "dirs.stamps";
const IGNORES_STAMPS: &str = "ignores.stamps";

const DIRS_MAGIC: &[u8; 8] = b"fmdirs\0\x02";
const IGNORES_MAGIC: &[u8; 8] = b"fmigns\0\x02";
/// Bytes of a row's stamp.
const STAMP: usize = 16;
/// The parent of the root row.
const NO_PARENT: u32 = u32::MAX;

/// Equals no stat, so its directory is listed.
const UNKNOWN: Stamp = Stamp {
    len: u64::MAX,
    mtime_ns: i64::MIN,
};
/// Equals a failed stat.
const ABSENT: Stamp = Stamp {
    len: u64::MAX,
    mtime_ns: i64::MAX,
};
/// A stamp this close to the index start may hide a change in the same
/// timestamp tick.
const RACY: Duration = Duration::from_secs(2);

/// Write `dirs.stamps` and `ignores.stamps` of `walk` from `root`, which began at `started`.
pub fn write_walk(
    output: &Path,
    root: &Path,
    walk: &WalkNotes,
    started: SystemTime,
) -> Result<(), String> {
    let since = started
        .checked_sub(RACY)
        .unwrap_or(UNIX_EPOCH)
        .duration_since(UNIX_EPOCH);
    let racy = since.map_or(i64::MIN, |d| {
        i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
    });
    let vouched = |s: Option<Stamp>| s.filter(|s| s.mtime_ns < racy).unwrap_or(UNKNOWN);
    let dirs = ascending(walk.dirs.iter().map(|(rel, s)| (rel.as_str(), vouched(*s))));
    let rows: Vec<Row> = dirs
        .iter()
        .map(|&(rel, stamp)| {
            let up = rel.rsplit_once('/').map_or("", |(up, _)| up);
            let parent = dirs.binary_search_by(|&(r, _)| r.cmp(up)).ok();
            let parent = parent
                .filter(|_| !rel.is_empty())
                .and_then(|at| u32::try_from(at).ok());
            Row {
                rel,
                stamp,
                parent: parent.unwrap_or(NO_PARENT),
            }
        })
        .collect();
    write_table(&output.join(DIRS_STAMPS), DIRS_MAGIC, None, &rows)?;
    let ignores = ascending(
        walk.ignores
            .iter()
            .map(|(rel, s)| (rel.as_str(), s.map_or(ABSENT, |s| vouched(Some(s))))),
    );
    let (always, rest): (Vec<_>, Vec<_>) = ignores
        .into_iter()
        .partition(|&(rel, s)| always(root, rel, s));
    let n = always.len();
    let rows: Vec<Row> = (always.into_iter().chain(rest))
        .map(|(rel, stamp)| Row {
            rel,
            stamp,
            parent: NO_PARENT,
        })
        .collect();
    write_table(&output.join(IGNORES_STAMPS), IGNORES_MAGIC, Some(n), &rows)
}

/// A row to write.
struct Row<'a> {
    rel: &'a str,
    stamp: Stamp,
    parent: u32,
}

/// Whether an ignore row is checked at every load: outside the tree, in
/// its root, a `.git/info/exclude` (hidden, so watchman does not report
/// it), racy, a symlink (watchman does not report an edit of its target), or
/// one that is no ignore file of a directory of the tree.
fn always(root: &Path, rel: &str, stamp: Stamp) -> bool {
    rel.starts_with("../")
        || Path::new(rel).is_absolute()
        || !rel.contains('/')
        || rel.ends_with(".git/info/exclude")
        || stamp == UNKNOWN
        // A row that governs no directory of the tree (a relative
        // `core.excludesFile` such as `conf/ignore`) is not one that a
        // report of watchman can bring back.
        || crate::walk::ignore_file_dir(rel).is_none()
        || std::fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.is_symlink())
}

/// `rows` ascending; paths that collide (lossy names) are kept once,
/// [`UNKNOWN`].
fn ascending<'a>(rows: impl Iterator<Item = (&'a str, Stamp)>) -> Vec<(&'a str, Stamp)> {
    let mut rows: Vec<_> = rows.collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    let mut out: Vec<(&str, Stamp)> = Vec::with_capacity(rows.len());
    for (rel, stamp) in rows {
        match out.last_mut() {
            Some(last) if last.0 == rel => last.1 = UNKNOWN,
            _ => out.push((rel, stamp)),
        }
    }
    out
}

/// The table of `rows` at `path`: the parent of each row is written for
/// `dirs.stamps` only, which has no `always` count.
fn write_table(
    path: &Path,
    magic: &[u8; 8],
    always: Option<usize>,
    rows: &[Row],
) -> Result<(), String> {
    let mut out = magic.to_vec();
    out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
    out.extend(always.iter().flat_map(|n| (*n as u64).to_le_bytes()));
    for row in rows {
        out.extend_from_slice(&row.stamp.len.to_le_bytes());
        out.extend_from_slice(&row.stamp.mtime_ns.to_le_bytes());
        if always.is_none() {
            out.extend_from_slice(&row.parent.to_le_bytes());
        }
    }
    let mut end = 0u64;
    for row in rows {
        end += row.rel.len() as u64;
        out.extend_from_slice(&end.to_le_bytes());
    }
    for row in rows {
        out.extend_from_slice(row.rel.as_bytes());
    }
    std::fs::write(path, out).map_err(|e| format!("error: cannot write {}: {e}", path.display()))
}

/// `N` bytes at `at`.
fn word<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

/// A mapped table of ascending paths with a stamp each.
struct Table {
    store: Store,
    origin: PathBuf,
    /// Where the rows start, and the bytes of each.
    rows_at: usize,
    stride: usize,
    /// Rows below this belong to the always-checked run; 0 when there is none.
    always: usize,
    paths: FileTable,
}

impl Table {
    /// `None` when absent or of another layout; one of this layout whose
    /// size, header or root the bytes contradict is refused.
    fn open(path: &Path, magic: &[u8; 8], ignores: bool) -> Result<Option<Self>, String> {
        let cannot = |e: std::io::Error| format!("error: cannot read {}: {e}", path.display());
        let tampered =
            |why: &str| format!("error: {} {why}; refusing a tampered index", path.display());
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(cannot(e)),
        };
        if file.metadata().map_err(cannot)?.len() < magic.len() as u64 {
            return Err(tampered("is truncated"));
        }
        // Safety: the index is read-only while loaded, as `blobs.shard` is.
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(cannot)?;
        if map.get(..magic.len()) != Some(&magic[..]) {
            return Ok(None);
        }
        let store = Store::new(map);
        let bytes: &[u8] = &store;
        let stride = STAMP + if ignores { 0 } else { 4 };
        let head = 16 + 8 * usize::from(ignores);
        let Some(count) = word(bytes, 8).and_then(|w| usize::try_from(u64::from_le_bytes(w)).ok())
        else {
            return Err(tampered("is truncated"));
        };
        let always = match ignores {
            true => word(bytes, 16).and_then(|w| usize::try_from(u64::from_le_bytes(w)).ok()),
            false => Some(0),
        };
        let Some(always) = always.filter(|&n| n <= count) else {
            return Err(tampered("counts more always-checked rows than rows"));
        };
        let ends_at = count
            .checked_mul(stride)
            .and_then(|rows| rows.checked_add(head));
        let text_at = ends_at
            .zip(count.checked_mul(8))
            .and_then(|(at, n)| at.checked_add(n));
        let (Some(ends_at), Some(text_at)) = (ends_at, text_at) else {
            return Err(tampered("counts more rows than a file can hold"));
        };
        if bytes.len() < text_at {
            return Err(tampered("is truncated"));
        }
        let last = match count {
            0 => 0,
            _ => word(bytes, text_at - 8).map_or(u64::MAX, u64::from_le_bytes),
        };
        let want = usize::try_from(last)
            .ok()
            .and_then(|n| text_at.checked_add(n));
        if want != Some(bytes.len()) {
            return Err(tampered(&format!(
                "holds {} byte(s), want {} for {count} row(s)",
                bytes.len(),
                want.map_or("more".to_owned(), |n| n.to_string())
            )));
        }
        let table = Self {
            paths: FileTable::from_parts(store.clone(), ends_at, text_at, count, path),
            store,
            origin: path.to_owned(),
            rows_at: head,
            stride,
            always,
        };
        if ignores && always < count {
            // The first row after the always-checked run is not one of them.
            let rel = table.path(always)?;
            let fixed = rel.starts_with("../")
                || Path::new(rel).is_absolute()
                || !rel.contains('/')
                || rel.ends_with(".git/info/exclude")
                || table.stamp(always)? == UNKNOWN;
            if fixed {
                return Err(tampered("counts fewer always-checked rows than it holds"));
            }
        }
        if !ignores {
            let root = count > 0
                && word(&table.store, ends_at).map(u64::from_le_bytes) == Some(0)
                && table.parent_word(0) == Some(NO_PARENT);
            if !root {
                return Err(tampered("does not start with the root"));
            }
        }
        Ok(Some(table))
    }

    fn len(&self) -> usize {
        self.paths.len()
    }

    fn refusal(&self, why: &str) -> String {
        format!("error: {} {why}; re-run `index`", self.origin.display())
    }

    /// Path `i`, checked.
    fn path(&self, i: usize) -> Result<&str, String> {
        match self.paths.path(i)? {
            Some(path) => Ok(path),
            None => Err(self.refusal(&format!("has no row {i}"))),
        }
    }

    fn row_at(&self, i: usize) -> Option<usize> {
        (i < self.len()).then(|| self.rows_at + i * self.stride)
    }

    /// The stamp of row `i`.
    fn stamp(&self, i: usize) -> Result<Stamp, String> {
        let at = self.row_at(i);
        let words = at.and_then(|at| Some((word(&self.store, at)?, word(&self.store, at + 8)?)));
        let (len, mtime) = words.ok_or_else(|| self.refusal(&format!("has no row {i}")))?;
        Ok(Stamp {
            len: u64::from_le_bytes(len),
            mtime_ns: i64::from_le_bytes(mtime),
        })
    }

    fn parent_word(&self, i: usize) -> Option<u32> {
        let at = self.row_at(i)? + STAMP;
        word(&self.store, at).map(u32::from_le_bytes)
    }

    /// The row of row `i`'s parent directory, which comes before it.
    fn parent(&self, i: usize) -> Result<Option<usize>, String> {
        match self.parent_word(i) {
            Some(NO_PARENT) if i == 0 => Ok(None),
            // The parent must be the row of the path's directory.
            Some(p) if (p as usize) < i => {
                let rel = self.path(i)?;
                let up = rel.rsplit_once('/').map_or("", |(up, _)| up);
                if self.path(p as usize)? != up {
                    return Err(self.refusal(&format!("records an invalid parent for row {i}")));
                }
                Ok(Some(p as usize))
            }
            _ => Err(self.refusal(&format!("records an invalid parent for row {i}"))),
        }
    }

    /// The first row of `range` whose path is not below `key`.
    fn seek(&self, range: std::ops::Range<usize>, key: &str) -> Result<usize, String> {
        self.paths.partition_point(range, |p| p < key)
    }

    /// The row of `rel` in `range`.
    fn find_in(&self, range: std::ops::Range<usize>, rel: &str) -> Result<Option<usize>, String> {
        let end = range.end;
        let at = self.seek(range, rel)?;
        Ok(if at < end && self.path(at)? == rel {
            Some(at)
        } else {
            None
        })
    }

    /// The row of `rel`, in either run.
    fn find(&self, rel: &str) -> Result<Option<usize>, String> {
        match self.find_in(self.always..self.len(), rel)? {
            Some(at) => Ok(Some(at)),
            None => self.find_in(0..self.always, rel),
        }
    }
}

/// The items of an ascending path list directly in directory `dir` (`""`
/// the root), skipping each subdirectory's run; `path(i)` reads item `i`,
/// `seek(key)` is the first item not below `key`. The refusal when the list
/// is not ascending names `manifest.bin`, the list that callers outside
/// this module read.
pub fn direct<'a>(
    dir: &str,
    len: usize,
    path: impl Fn(usize) -> Result<&'a str, String>,
    seek: impl Fn(&str) -> Result<usize, String>,
) -> Result<Vec<usize>, String> {
    let refusal = || {
        let file = crate::manifest::MANIFEST_BIN;
        format!("error: {file} is not ascending; re-run `index`")
    };
    direct_in(dir, len, path, seek, refusal)
}

/// [`direct`], with the refusal for a list that is not ascending given by
/// the caller, which names its file.
fn direct_in<'a>(
    dir: &str,
    len: usize,
    path: impl Fn(usize) -> Result<&'a str, String>,
    seek: impl Fn(&str) -> Result<usize, String>,
    out_of_order: impl Fn() -> String,
) -> Result<Vec<usize>, String> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let (mut at, mut out) = (seek(&prefix)?, Vec::new());
    while at < len {
        let Some(rest) = path(at)?.strip_prefix(prefix.as_str()) else {
            break;
        };
        match rest.find('/') {
            // `0` follows `/`: past every path under that subdirectory.
            Some(slash) => {
                let past = seek(&format!("{prefix}{}0", &rest[..slash]))?;
                if past <= at {
                    return Err(out_of_order());
                }
                at = past;
            }
            None => {
                out.extend((!rest.is_empty()).then_some(at));
                at += 1;
            }
        }
    }
    Ok(out)
}

/// `dirs.stamps` and `ignores.stamps`, as `index` wrote them.
pub struct Recorded {
    dirs: Table,
    ignores: Table,
}

impl Recorded {
    /// `None` when either is absent or of another layout; a malformed one is
    /// refused.
    pub fn open(index_dir: &Path) -> Result<Option<Self>, String> {
        let dirs = Table::open(&index_dir.join(DIRS_STAMPS), DIRS_MAGIC, false)?;
        let Some(dirs) = dirs else { return Ok(None) };
        let ignores = Table::open(&index_dir.join(IGNORES_STAMPS), IGNORES_MAGIC, true)?;
        Ok(ignores.map(|ignores| Self { dirs, ignores }))
    }

    pub fn is_dir(&self, rel: &str) -> Result<bool, String> {
        Ok(self.dirs.find(rel)?.is_some())
    }

    /// Whether ignore file `rel` is recorded.
    pub fn is_ignore(&self, rel: &str) -> Result<bool, String> {
        Ok(self.ignores.find(rel)?.is_some())
    }

    /// The recorded dirs directly in `rel`, each with its stamp.
    pub fn child_dirs(&self, rel: &str) -> Result<Vec<(&str, Stamp)>, String> {
        let dirs = &self.dirs;
        let seek = |k: &str| dirs.seek(0..dirs.len(), k);
        let rows = direct_in(
            rel,
            dirs.len(),
            |i| dirs.path(i),
            seek,
            || dirs.refusal("is not ascending"),
        )?;
        rows.into_iter()
            .map(|i| Ok((dirs.path(i)?, dirs.stamp(i)?)))
            .collect()
    }

    /// The recorded dirs the walk from `root` still reaches (`excluded`
    /// aside) whose stamp moved.
    pub fn changes(
        &self,
        root: &Path,
        excluded: &(dyn Fn(&str) -> bool + Sync),
    ) -> Result<Vec<PathBuf>, String> {
        let rows: Vec<usize> = (0..self.dirs.len()).collect();
        let tree = Root::open(root);
        let now = parallel(&rows, |&i| Ok(tree.dir(self.dirs.path(i)?)));
        let now = now.into_iter().collect::<Result<Vec<_>, String>>()?;
        // A parent sorts before its children.
        let mut live = vec![false; rows.len()];
        let mut changed = Vec::new();
        let mut prev: Option<&str> = None;
        for i in rows {
            let rel = self.dirs.path(i)?;
            if prev.is_some_and(|p| p >= rel) {
                return Err(self.dirs.refusal("is not ascending"));
            }
            prev = Some(rel);
            let reached = match self.dirs.parent(i)? {
                None => i == 0,
                Some(parent) => live[parent],
            };
            live[i] = reached && now[i].is_some() && !excluded(rel);
            if live[i] && now[i] != Some(self.dirs.stamp(i)?) {
                changed.push(if rel.is_empty() {
                    root.to_path_buf()
                } else {
                    root.join(rel)
                });
            }
        }
        Ok(changed)
    }

    /// What changed since `index` in the ignore inputs, and in the ignore
    /// files of the `changed` dirs. The rows checked are all of them, or
    /// with `reported` (the recorded ignore files watchman named) those
    /// that every load checks and `reported`.
    pub fn ignore_scopes(
        &self,
        root: &Path,
        changed: &[PathBuf],
        reported: Option<&[String]>,
    ) -> Result<IgnoreScopes, String> {
        let table = &self.ignores;
        let mut rows: Vec<usize> = match reported {
            None => (0..table.len()).collect(),
            Some(reported) => {
                let named = reported.iter().map(|rel| table.find(rel));
                let mut rows: Vec<usize> = (0..table.always).collect();
                for found in named {
                    rows.extend(found?);
                }
                rows
            }
        };
        rows.sort_unstable();
        rows.dedup();
        let tree = Root::open(root);
        let moved = parallel(&rows, |&i| {
            let now = stat_ignore(&tree, table.path(i)?).unwrap_or(ABSENT);
            Ok(now != table.stamp(i)?)
        });
        let moved = moved.into_iter().collect::<Result<Vec<bool>, String>>()?;
        // A racy row never matches, so its dir is walked again; it is not
        // known to have changed, so it is not named.
        let (mut scopes, mut names, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        for (&i, _) in rows.iter().zip(&moved).filter(|&(_, &m)| m) {
            let rel = table.path(i)?;
            scopes.push(match crate::walk::ignore_file_dir(rel) {
                Some(dir) if !rel.starts_with("../") && !Path::new(rel).is_absolute() => {
                    dir.to_owned()
                }
                _ => String::new(),
            });
            if table.stamp(i)? != UNKNOWN {
                names.push(rel.to_owned());
                if i >= table.always {
                    kept.push(rel.to_owned());
                }
            }
        }
        let mut found = Vec::new();
        for dir in changed {
            let Some(rel) = dir.strip_prefix(root).ok().and_then(Path::to_str) else {
                continue;
            };
            let before = found.len();
            for name in crate::walk::ignore_names() {
                let file = crate::walk::join_rel(rel, name);
                if tree.file(&file).is_some() && table.find(&file)?.is_none() {
                    found.push(file);
                }
            }
            if found.len() > before {
                scopes.push(rel.to_owned());
            }
        }
        Ok(IgnoreScopes {
            scopes: outermost(scopes),
            found,
            moved: names,
            kept,
        })
    }
}

/// [`Recorded::ignore_scopes`]: what a changed ignore input makes a load
/// walk again.
pub struct IgnoreScopes {
    /// The root-relative dirs to walk again, outermost only, ascending.
    pub scopes: Vec<String>,
    /// The ignore files in the changed dirs that the index did not record.
    pub found: Vec<String>,
    /// The recorded ignore inputs that moved, as recorded; not a racy one,
    /// which is walked again without being named.
    pub moved: Vec<String>,
    /// Those of `moved` that only a report brings to a load: the baseline
    /// keeps them until they match their stamp again.
    pub kept: Vec<String>,
}

/// The stamp of the ignore file of an ignores row, `None` when absent: one
/// below the root is statted against the root, one outside it by its path.
fn stat_ignore(tree: &Root, rel: &str) -> Option<Stamp> {
    if rel.starts_with("../") || Path::new(rel).is_absolute() {
        return crate::walk::stamp(&resolve(tree.path(), rel));
    }
    tree.file(rel)
}

/// `rel` of an ignores row against `root`: `../` climbs, an absolute path is itself.
fn resolve(root: &Path, rel: &str) -> PathBuf {
    let mut base = root;
    let mut rest = rel;
    while let Some(up) = rest.strip_prefix("../") {
        base = base.parent().unwrap_or(base);
        rest = up;
    }
    base.join(rest)
}

/// Ascending, deduped, without any dir under another.
pub fn outermost(mut dirs: Vec<String>) -> Vec<String> {
    dirs.sort_unstable();
    dirs.dedup();
    let mut kept: Vec<String> = Vec::new();
    for dir in dirs {
        let nested = kept.iter().any(|top| {
            top.is_empty()
                || dir
                    .strip_prefix(top.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        });
        if !nested {
            kept.push(dir);
        }
    }
    kept
}

#[cfg(test)]
mod tests;
