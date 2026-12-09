//! The manifest's paths: one text, one end offset per path, both read in
//! place in the bytes of `manifest.bin`.

use std::fmt;
use std::ops::{Deref, Index, Range};
use std::panic::RefUnwindSafe;
use std::path::Path;
use std::sync::Arc;

use serde::{Serialize, Serializer};
use zerocopy::little_endian::U64;
use zerocopy::{FromBytes, IntoBytes};

/// What holds the bytes of a manifest file.
pub(crate) trait Bytes: AsRef<[u8]> + Send + Sync + RefUnwindSafe {}

impl<T: AsRef<[u8]> + Send + Sync + RefUnwindSafe> Bytes for T {}

/// The bytes of a manifest, shared by the tables that view them.
#[derive(Clone)]
pub(crate) struct Store(Arc<dyn Bytes>);

impl Store {
    pub(crate) fn new(bytes: impl Bytes + 'static) -> Self {
        Self(Arc::new(bytes))
    }
}

impl Deref for Store {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

/// The ends of consecutive byte ranges: range `i` runs from the end of
/// range `i - 1` (0 for the first) to its own end. The words are read where
/// they lie in the manifest's bytes. Nothing is checked when the table is
/// made but its length: each read checks its own range, so a damaged end
/// fails the reads that touch it and no others.
#[derive(Clone)]
pub struct EndTable {
    store: Store,
    /// Where the `len` ends start in `store`: little-endian u64 words.
    at: usize,
    len: usize,
    /// What a range holds, for a refusal: "path" or "document".
    what: &'static str,
    /// The manifest, named in a refusal.
    origin: Arc<Path>,
}

impl EndTable {
    pub(super) fn new(
        store: Store,
        at: usize,
        len: usize,
        what: &'static str,
        origin: &Path,
    ) -> Self {
        Self {
            store,
            at,
            len,
            what,
            origin: origin.into(),
        }
    }

    /// The ends, as the decoder found them.
    fn words(&self) -> &[U64] {
        let ends = self.store.get(self.at..).unwrap_or_default();
        <[U64]>::ref_from_prefix_with_elems(ends, self.len).map_or(&[], |(ends, _)| ends)
    }

    /// The table of documents of the given lengths, as the index writes
    /// them: the sums are checked, so a table never wraps past [`u64::MAX`].
    pub fn from_lengths(lens: impl IntoIterator<Item = u64>) -> Result<Self, String> {
        let (mut bytes, mut end) = (Vec::new(), 0u64);
        for len in lens {
            end = end.checked_add(len).ok_or_else(|| {
                "error: document lengths sum past u64::MAX; refusing a skewed index".to_string()
            })?;
            bytes.extend_from_slice(U64::new(end).as_bytes());
        }
        let len = bytes.len() / 8;
        let origin = Path::new(super::MANIFEST_BIN);
        Ok(Self::new(Store::new(bytes), 0, len, "document", origin))
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The end of the last range, 0 for none: the whole they cut up. In
    /// O(1), whatever the table holds.
    pub fn last(&self) -> u64 {
        self.words().last().map_or(0, |end| end.get())
    }

    /// The ends, as the manifest writes them.
    pub(super) fn ends(&self) -> impl Iterator<Item = u64> + '_ {
        self.words().iter().map(|end| end.get())
    }

    /// The bytes that ranges `ids` cover together: `None` unless the end
    /// before the first is at most the end of the last, which is at most
    /// the last end of the table.
    fn bounds(&self, ids: Range<usize>) -> Option<Range<u64>> {
        let ends = self.words();
        let at = |i: usize| match i.checked_sub(1) {
            None => Some(0),
            Some(prev) => ends.get(prev).map(|end| end.get()),
        };
        let (lo, hi) = (at(ids.start)?, at(ids.end)?);
        (ids.start <= ids.end && lo <= hi && hi <= self.last()).then_some(lo..hi)
    }

    /// The bytes that documents `ids` cover together, as one range, in
    /// O(1); an error names the manifest when one lies outside the table.
    pub fn span(&self, ids: Range<usize>) -> Result<Range<u64>, String> {
        self.bounds(ids.clone()).ok_or_else(|| match ids.len() {
            1 => self.invalid(ids.start),
            _ => self.refusal(&format!(
                "records an invalid range for {}s {} to {}",
                self.what,
                ids.start,
                ids.end.saturating_sub(1)
            )),
        })
    }

    /// The bytes of range `id`.
    pub fn range(&self, id: usize) -> Result<Range<u64>, String> {
        self.span(id..id.saturating_add(1))
    }

    /// The length of range `id`.
    pub fn length(&self, id: usize) -> Result<u64, String> {
        self.range(id).map(|r| r.end - r.start)
    }

    fn refusal(&self, why: &str) -> String {
        format!("error: {} {why}; re-run `index`", self.origin.display())
    }

    /// The refusal of the range `id`.
    fn invalid(&self, id: usize) -> String {
        self.refusal(&format!("records an invalid range for {} {id}", self.what))
    }
}

impl Default for EndTable {
    fn default() -> Self {
        let origin = Path::new(super::MANIFEST_BIN);
        Self::new(Store::new(Vec::<u8>::new()), 0, 0, "document", origin)
    }
}

/// Equal when they hold the same ends.
impl PartialEq for EndTable {
    fn eq(&self, other: &Self) -> bool {
        self.words() == other.words()
    }
}

impl Eq for EndTable {}

impl fmt::Debug for EndTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.words()
            .iter()
            .map(|end| end.get())
            .collect::<Vec<_>>()
            .fmt(f)
    }
}

/// The lengths of the ranges as a JSON list of numbers, which is what
/// `status --json` prints; a damaged end fails the encoding.
impl Serialize for EndTable {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(
            (0..self.len)
                .map(|id| self.length(id))
                .collect::<Result<Vec<_>, _>>()
                .map_err(serde::ser::Error::custom)?,
        )
    }
}

/// Corpus-relative paths by doc id, held as one text: path `i` runs from
/// the end of path `i - 1` (0 for the first) to its own end. The ends and
/// the text are read where they lie in the manifest's bytes.
///
/// The decoder checks that the last end is the length of the text, and no
/// other end. A path is checked when it is read: [`Self::path`] checks its
/// range and its UTF-8, [`Self::checked`] all of them.
#[derive(Clone)]
pub struct FileTable {
    ends: EndTable,
    /// Where the path text starts in the manifest's bytes; it runs to the end.
    text_at: usize,
}

impl Default for FileTable {
    fn default() -> Self {
        std::iter::empty::<&str>().collect()
    }
}

/// Equal when they hold the same paths.
impl PartialEq for FileTable {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|id| self.raw(id) == other.raw(id))
    }
}

impl Eq for FileTable {}

impl FileTable {
    // A table is never empty when built.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    fn text(&self) -> &[u8] {
        self.ends.store.get(self.text_at..).unwrap_or_default()
    }

    /// The bytes of path `id`, unchecked; `None` past the last path, and
    /// for a path whose range is not between its neighbours' ends. An end
    /// out of order also grows the path next to it, which would read as the
    /// bytes of both, so the ends around the range must ascend too.
    pub fn raw(&self, id: usize) -> Option<&[u8]> {
        let range = self.ends.bounds(id..id.checked_add(1)?)?;
        let ends = self.ends.words();
        let before = id.checked_sub(2).map_or(0, |i| ends[i].get());
        let after = ends.get(id + 1).map_or(range.end, |end| end.get());
        (before <= range.start && range.end <= after).then_some(())?;
        self.text()
            .get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    }

    /// Path `id`, checked; `None` past the last path. A path that is not
    /// UTF-8, or that an end cuts inside a character, is refused with the
    /// manifest's name.
    pub fn path(&self, id: usize) -> Result<Option<&str>, String> {
        if id >= self.len() {
            return Ok(None);
        }
        let bytes = self.raw(id).ok_or_else(|| self.ends.invalid(id))?;
        std::str::from_utf8(bytes)
            .map(Some)
            .map_err(|_| self.refusal("holds a path that is not UTF-8"))
    }

    /// Every path, checked once over the whole text: for the users of
    /// every path. Refuses a text that is not UTF-8, then an end that cuts
    /// inside a character, with the manifest's name.
    pub fn checked(&self) -> Result<Checked<'_>, String> {
        let text = std::str::from_utf8(self.text())
            .map_err(|_| self.refusal("holds a path that is not UTF-8"))?;
        let ends = self.ends.words();
        if let Some(i) = ends.windows(2).position(|w| w[0].get() > w[1].get()) {
            return Err(self.refusal(&format!(
                "records the end of path {} before the end of path {i}",
                i + 1
            )));
        }
        if let Some(id) = ends
            .iter()
            .position(|e| usize::try_from(e.get()).map_or(true, |e| !text.is_char_boundary(e)))
        {
            return Err(self.refusal(&format!("cuts path {id} inside a character")));
        }
        Ok(Checked { text, ends })
    }

    /// The paths of `range`, checked as [`Self::checked`] checks them all,
    /// but over their bytes only: one UTF-8 pass over the contiguous text of
    /// the range, then one boundary check of each end. Ids past the last
    /// path are ignored.
    pub fn check_range(&self, range: Range<usize>) -> Result<(), String> {
        let range = range.start.min(self.len())..range.end.min(self.len());
        if range.is_empty() {
            return Ok(());
        }
        let ends = self.ends.words();
        let at = |id: usize| usize::try_from(ends[id].get()).ok();
        // The ends of the range ascend from the one before it: else a path
        // is not between its neighbours' ends, and the range is no text.
        let mut prev = range
            .start
            .checked_sub(1)
            .map_or(0, |first| ends[first].get());
        let last = self.text().len() as u64;
        for id in range.clone() {
            let end = ends[id].get();
            if end < prev || end > last {
                return Err(self.ends.invalid(id));
            }
            prev = end;
        }
        // The ends next to the range ascend too: one out of order grows the
        // path beside it (see [`Self::raw`]).
        let before = range.start.checked_sub(2).map(|i| ends[i].get());
        if before.is_some_and(|before| before > ends[range.start - 1].get()) {
            return Err(self.ends.invalid(range.start));
        }
        if ends.get(range.end).is_some_and(|after| after.get() < prev) {
            return Err(self.ends.invalid(range.end - 1));
        }
        let lo = match range.start {
            0 => Some(0),
            first => at(first - 1),
        };
        let bytes = lo
            .zip(at(range.end - 1))
            .and_then(|(lo, hi)| self.text().get(lo..hi).map(|bytes| (lo, bytes)));
        let not_utf8 = || self.refusal("holds a path that is not UTF-8");
        let (lo, bytes) = bytes.ok_or_else(not_utf8)?;
        let text = std::str::from_utf8(bytes).map_err(|_| not_utf8())?;
        match range
            .clone()
            .find(|&id| at(id).is_none_or(|end| !text.is_char_boundary(end.wrapping_sub(lo))))
        {
            Some(id) => Err(self.refusal(&format!("cuts path {id} inside a character"))),
            None => Ok(()),
        }
    }

    /// The first id in `range` whose path fails `pred`, as
    /// [`slice::partition_point`]; a path read on the way is checked.
    pub fn partition_point(
        &self,
        range: Range<usize>,
        mut pred: impl FnMut(&str) -> bool,
    ) -> Result<usize, String> {
        let mut failed = None;
        let at = partition_ids(range, |id| match self.path(id) {
            Ok(path) => path.is_some_and(&mut pred),
            Err(e) => {
                failed.get_or_insert(e);
                false
            }
        });
        failed.map_or(Ok(at), Err)
    }

    fn refusal(&self, why: &str) -> String {
        self.ends.refusal(why)
    }

    /// The table of the `len` ends at `ends_at` in `store`, cutting the
    /// text that runs from `text_at` to the end of `store`, read from the
    /// manifest at `origin`. The caller has checked that the last end is
    /// the length of the text.
    pub(crate) fn from_parts(
        store: Store,
        ends_at: usize,
        text_at: usize,
        len: usize,
        origin: &Path,
    ) -> Self {
        Self {
            ends: EndTable::new(store, ends_at, len, "path", origin),
            text_at,
        }
    }
}

/// The paths of a [`FileTable`] whose text has been checked whole: every
/// read is infallible.
#[derive(Clone, Copy)]
pub struct Checked<'a> {
    text: &'a str,
    ends: &'a [U64],
}

impl<'a> Checked<'a> {
    // A table is never empty when built.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Path `id`; `None` past the last path.
    pub fn get(&self, id: usize) -> Option<&'a str> {
        (id < self.len()).then(|| self.at(id))
    }

    /// The paths in id order.
    pub fn iter(self) -> impl DoubleEndedIterator<Item = &'a str> + ExactSizeIterator + Clone {
        (0..self.len()).map(move |id| self.at(id))
    }

    /// Path `id`, which is below [`Self::len`].
    fn at(self, id: usize) -> &'a str {
        let hi = self.ends[id].get() as usize;
        let lo = id
            .checked_sub(1)
            .map_or(0, |prev| self.ends[prev].get() as usize);
        // Both ends are char boundaries of `text`: [`FileTable::checked`].
        &self.text[lo..hi]
    }

    /// The first id in `range` whose path fails `pred`, as
    /// [`slice::partition_point`] over that part of the table.
    pub fn partition_point(
        &self,
        range: Range<usize>,
        mut pred: impl FnMut(&str) -> bool,
    ) -> usize {
        partition_ids(range, |id| pred(&self[id]))
    }

    /// As [`slice::binary_search`] over an ascending table.
    pub fn binary_search(&self, path: &str) -> Result<usize, usize> {
        let at = self.partition_point(0..self.len(), |p| p < path);
        match self.get(at) {
            Some(p) if p == path => Ok(at),
            _ => Err(at),
        }
    }

    pub fn is_sorted(&self) -> bool {
        self.iter().is_sorted()
    }
}

impl Index<usize> for Checked<'_> {
    type Output = str;

    fn index(&self, id: usize) -> &str {
        match self.get(id) {
            Some(path) => path,
            None => panic!("path {id} of {}", self.len()),
        }
    }
}

/// The paths of a manifest, in ascending order, whichever way they are
/// read: a [`Checked`] table cannot fail, a [`FileTable`] checks each path it
/// reads and no others.
#[allow(clippy::len_without_is_empty)]
pub trait Paths: Copy + Sync {
    fn len(&self) -> usize;

    /// Path `id`; an id past the last path is refused.
    fn path(&self, id: usize) -> Result<&str, String>;

    /// The first id in `range` whose path fails `pred`, as
    /// [`slice::partition_point`].
    fn partition_point(
        &self,
        range: Range<usize>,
        pred: impl FnMut(&str) -> bool,
    ) -> Result<usize, String>;

    /// The id of `path`, if listed.
    fn find(&self, path: &str) -> Result<Option<usize>, String> {
        let at = self.partition_point(0..self.len(), |p| p < path)?;
        Ok(match at < self.len() && self.path(at)? == path {
            true => Some(at),
            false => None,
        })
    }
}

impl Paths for Checked<'_> {
    fn len(&self) -> usize {
        Checked::len(self)
    }

    fn path(&self, id: usize) -> Result<&str, String> {
        self.get(id)
            .ok_or_else(|| format!("error: path {id} is past the last of {}", self.len()))
    }

    fn partition_point(
        &self,
        range: Range<usize>,
        pred: impl FnMut(&str) -> bool,
    ) -> Result<usize, String> {
        Ok(Checked::partition_point(self, range, pred))
    }
}

impl Paths for &FileTable {
    fn len(&self) -> usize {
        FileTable::len(self)
    }

    fn path(&self, id: usize) -> Result<&str, String> {
        match FileTable::path(self, id)? {
            Some(path) => Ok(path),
            None => Err(self.ends.invalid(id)),
        }
    }

    fn partition_point(
        &self,
        range: Range<usize>,
        pred: impl FnMut(&str) -> bool,
    ) -> Result<usize, String> {
        FileTable::partition_point(self, range, pred)
    }
}

/// The first index in `range` where `pred` fails, as
/// [`slice::partition_point`] over the indices: `pred` holds on a prefix
/// of `range` and fails on the rest.
pub fn partition_ids(range: Range<usize>, mut pred: impl FnMut(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (range.start, range.end);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// A table of `paths` in one block of its own: the ends, then the text.
impl<S: AsRef<str>> FromIterator<S> for FileTable {
    fn from_iter<I: IntoIterator<Item = S>>(paths: I) -> Self {
        let (mut ends, mut text) = (Vec::new(), Vec::new());
        for path in paths {
            text.extend_from_slice(path.as_ref().as_bytes());
            ends.extend_from_slice(U64::new(text.len() as u64).as_bytes());
        }
        let (len, text_at) = (ends.len() / 8, ends.len());
        ends.extend_from_slice(&text);
        Self::from_parts(Store::new(ends), 0, text_at, len, Path::new(""))
    }
}

impl fmt::Debug for FileTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paths =
            (0..self.len()).map(|id| String::from_utf8_lossy(self.raw(id).unwrap_or_default()));
        f.debug_list().entries(paths).finish()
    }
}

/// A JSON list of strings, as a `Vec<String>` would be; a path that is not
/// UTF-8 fails the encoding.
impl Serialize for FileTable {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let checked = self.checked().map_err(serde::ser::Error::custom)?;
        s.collect_seq(checked.iter())
    }
}

/// The document ends `ends`, as a manifest at `idx/manifest.bin` whose
/// table is damaged would give them.
#[cfg(any(test, feature = "test-support"))]
pub fn damaged_ends(ends: &[u64]) -> EndTable {
    let bytes: Vec<u8> = ends.iter().flat_map(|e| e.to_le_bytes()).collect();
    let at = Path::new("idx/manifest.bin");
    EndTable::new(Store::new(bytes), 0, ends.len(), "document", at)
}

/// The table of `text` cut at ascending `ends`, as a manifest at
/// `idx/manifest.bin` whose path text is damaged would give it.
#[cfg(any(test, feature = "test-support"))]
pub fn damaged(ends: &[u64], text: &[u8]) -> FileTable {
    let mut bytes: Vec<u8> = ends.iter().flat_map(|e| e.to_le_bytes()).collect();
    let text_at = bytes.len();
    bytes.extend_from_slice(text);
    let at = Path::new("idx/manifest.bin");
    FileTable::from_parts(Store::new(bytes), 0, text_at, ends.len(), at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(paths: &[&str]) -> FileTable {
        paths.iter().collect()
    }

    use super::damaged as raw_table;

    #[test]
    fn a_range_is_checked_as_the_whole_table_is() {
        let ok = table(&["a", "é/ü", "😀", "z"]);
        assert_eq!(ok.check_range(0..4), Ok(()));
        assert_eq!(ok.check_range(2..9), Ok(()));
        assert_eq!(ok.check_range(3..3), Ok(()));
        // "a", then "\xFF", then "z".
        let bad = raw_table(&[1, 2, 3], b"a\xFFz");
        assert_eq!(bad.check_range(0..1), Ok(()));
        assert_eq!(bad.check_range(2..3), Ok(()));
        for range in [0..3, 1..2, 1..3, 0..2] {
            assert_eq!(bad.check_range(range), Err(NOT_UTF8.to_owned()));
        }
        // "é" is cut between its bytes: the text is UTF-8, the ends are not.
        let cut = raw_table(&[1, 2, 3], b"\xC3\xA9z");
        assert_eq!(cut.check_range(0..1), Err(NOT_UTF8.to_owned()));
        assert_eq!(cut.check_range(1..2), Err(NOT_UTF8.to_owned()));
        assert_eq!(cut.check_range(2..3), Ok(()));
        let inner = raw_table(&[1, 2, 3], "aé".as_bytes());
        assert_eq!(
            inner
                .check_range(0..3)
                .err()
                .as_deref()
                .map(|e| e.contains("cuts path 1")),
            Some(true)
        );
    }

    #[test]
    fn paths_read_back_by_id() {
        let t = table(&["a/one.rs", "b", "é/ü.txt", "中/文", "😀"]);
        let c = t.checked().unwrap();
        assert_eq!((t.len(), c.len()), (5, 5));
        assert_eq!(c.get(0), Some("a/one.rs"));
        assert_eq!(c.get(2), Some("é/ü.txt"));
        assert_eq!(&c[3], "中/文");
        assert_eq!(&c[4], "😀");
        assert_eq!(c.get(5), None);
        assert_eq!(
            c.iter().collect::<Vec<_>>(),
            ["a/one.rs", "b", "é/ü.txt", "中/文", "😀"]
        );
        assert_eq!(c.iter().len(), 5);
        assert_eq!(c.iter().next_back(), Some("😀"));
        // One path read alone gives what the whole check gives.
        for id in 0..t.len() {
            assert_eq!(t.path(id), Ok(c.get(id)));
        }
        assert_eq!(t.path(5), Ok(None));
    }

    #[test]
    fn an_empty_table_holds_no_path() {
        let t = FileTable::default();
        let c = t.checked().unwrap();
        assert_eq!((t.len(), c.len()), (0, 0));
        assert_eq!(t.path(0), Ok(None));
        assert_eq!(c.get(0), None);
        assert_eq!(c.iter().count(), 0);
        assert_eq!(c.binary_search("a"), Err(0));
        assert!(c.is_sorted());
        assert_eq!(t, table(&[]));
        // An empty path is a path.
        let t = table(&[""]);
        assert_eq!((t.len(), t.path(0)), (1, Ok(Some(""))));
    }

    #[test]
    fn searches_match_the_slice_ones() {
        let paths = ["a", "a/b", "a/c", "b", "b/d", "c"];
        let t = table(&paths);
        let c = t.checked().unwrap();
        for key in ["", "a", "a/", "a/b", "a/bb", "b", "bz", "c", "d"] {
            assert_eq!(c.binary_search(key), paths.binary_search(&key), "{key}");
        }
        for range in [0..6, 1..4, 3..6, 2..2] {
            for key in ["a", "a/c", "b", "z"] {
                let want = range.start + paths[range.clone()].partition_point(|p| *p < key);
                assert_eq!(c.partition_point(range.clone(), |p| p < key), want);
                assert_eq!(t.partition_point(range.clone(), |p| p < key), Ok(want));
            }
        }
        assert!(c.is_sorted());
        assert!(!table(&["b", "a"]).checked().unwrap().is_sorted());
    }

    #[test]
    fn json_is_a_list_of_strings() {
        let paths = ["a\"b", "c\\d", "é", "line\nbreak", "tab\t", "\u{1F600}"];
        let t = table(&paths);
        let json = serde_json::to_string(&t).unwrap();
        assert_eq!(json, serde_json::to_string(&paths).unwrap());
        assert_eq!(format!("{t:?}"), format!("{paths:?}"));
    }

    const NOT_UTF8: &str = "error: idx/manifest.bin holds a path that is not UTF-8; re-run `index`";

    /// A path that is not UTF-8 is refused when it is read, with the
    /// manifest's name; the others read back.
    #[test]
    fn a_damaged_path_is_refused_when_read() {
        // "a.c", "b\xFF", "d": one byte that is not UTF-8.
        let t = raw_table(&[3, 5, 6], b"a.cb\xFFd");
        assert_eq!(t.path(0), Ok(Some("a.c")));
        assert_eq!(t.path(1), Err(NOT_UTF8.to_owned()));
        assert_eq!(t.path(2), Ok(Some("d")));
        assert_eq!(t.checked().err(), Some(NOT_UTF8.to_owned()));
        assert!(
            serde_json::to_string(&t)
                .unwrap_err()
                .to_string()
                .contains(NOT_UTF8)
        );
        // A binary search that reads it stops there.
        assert_eq!(
            t.partition_point(0..3, |p| p < "c"),
            Err(NOT_UTF8.to_owned())
        );
        assert_eq!(t.partition_point(2..3, |p| p < "z"), Ok(3));
    }

    /// An end inside a character: the pieces on both sides are not UTF-8,
    /// while the text is.
    #[test]
    fn an_end_inside_a_character_is_refused_when_read() {
        // "é" is c3 a9: an end of 1 cuts it.
        let t = raw_table(&[1, 2, 3], "éb".as_bytes());
        assert_eq!(t.path(0), Err(NOT_UTF8.to_owned()));
        assert_eq!(t.path(1), Err(NOT_UTF8.to_owned()));
        assert_eq!(t.path(2), Ok(Some("b")));
        assert_eq!(
            t.checked().err().as_deref(),
            Some("error: idx/manifest.bin cuts path 0 inside a character; re-run `index`")
        );
        // The last path cut inside a character: the text is not UTF-8.
        let t = raw_table(&[1, 2], b"a\xC3");
        assert_eq!(t.path(0), Ok(Some("a")));
        assert_eq!(t.path(1), Err(NOT_UTF8.to_owned()));
        assert_eq!(t.checked().err(), Some(NOT_UTF8.to_owned()));
    }

    /// The whole check and the check of each path agree on every id, on
    /// paths of 1 to 4 bytes per character.
    #[test]
    fn the_two_checks_agree() {
        let paths: Vec<String> = (0..200)
            .map(|i| match i % 4 {
                0 => format!("src/m{i}.rs"),
                1 => format!("é/ü{i}.txt"),
                2 => format!("中文/{i}.c"),
                _ => format!("😀/{i}"),
            })
            .collect();
        let t: FileTable = paths.iter().collect();
        let c = t.checked().unwrap();
        for (id, want) in paths.iter().enumerate() {
            assert_eq!(t.path(id), Ok(Some(want.as_str())));
            assert_eq!(c.get(id), Some(want.as_str()));
        }
        assert!(c.iter().eq(paths.iter().map(String::as_str)));
    }
}
