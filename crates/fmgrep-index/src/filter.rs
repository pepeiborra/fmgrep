//! rg's `-g`, `--iglob` and PATH arguments.

use std::borrow::Cow;
use std::ops::Range;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

use crate::fetch::Paths;
use crate::manifest::FileTable;

/// A PATH argument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPath {
    /// Relative to the indexed root, `""` the root.
    pub path: String,
    /// As typed, `""` for the cwd of a search without PATH: its files print as
    /// `name` joined with the rest.
    pub name: String,
}

pub struct PathFilter {
    set: GlobSet,
    rules: Vec<Rule>,
    includes: usize,
    paths: Vec<SearchPath>,
    cwd: String,
    /// Whether two PATHs are equal or one lies under the other, so that a
    /// file may be reached by several.
    overlap: bool,
}

struct Rule {
    exclude: bool,
    dir_only: bool,
    /// What every path the glob matches starts with; None when case-folded.
    prefix: Option<String>,
}

impl PathFilter {
    /// None when nothing filters. `globs` then `iglobs` are gitignore lines
    /// whose `!` excludes. Under `paths` they see a file as rg run in `cwd`
    /// prints it; without, its root-relative path.
    pub fn new(
        globs: &[String],
        iglobs: &[String],
        case_insensitive: bool,
        paths: &[SearchPath],
        cwd: &str,
    ) -> Result<Option<Self>, String> {
        let lines = globs
            .iter()
            .map(|g| (g, case_insensitive))
            .chain(iglobs.iter().map(|g| (g, true)));
        let mut set = GlobSetBuilder::new();
        let mut rules = Vec::new();
        for (glob, fold) in lines {
            let Some((actual, mut rule)) = parse(glob) else {
                continue;
            };
            rule.prefix = (!fold).then(|| literal_prefix(&actual));
            let built = GlobBuilder::new(&actual)
                .literal_separator(true)
                .backslash_escape(true)
                .case_insensitive(fold)
                .build()
                .map_err(|e| format!("error: invalid glob '{glob}': {}", e.kind()))?;
            set.add(built);
            rules.push(rule);
        }
        if rules.is_empty() && paths.is_empty() {
            return Ok(None);
        }
        let set = set.build().map_err(|e| format!("error: {e}"))?;
        let overlap = paths.iter().enumerate().any(|(i, a)| {
            paths[i + 1..].iter().any(|b| {
                let (x, y) = (a.path.trim_end_matches('/'), b.path.trim_end_matches('/'));
                x == y || below(x, y).is_some() || below(y, x).is_some()
            })
        });
        Ok(Some(Self {
            overlap,
            set,
            includes: rules.iter().filter(|r| !r.exclude).count(),
            rules,
            paths: paths.to_vec(),
            cwd: cwd.to_owned(),
        }))
    }

    /// The PATHs as typed that `holds` finds no file of: it is given each
    /// PATH, as a path from the root of the tree, and says whether the index
    /// or the added files have a file at it or below it. A search with no
    /// PATH has none.
    pub fn unindexed(
        &self,
        mut holds: impl FnMut(&str) -> Result<bool, String>,
    ) -> Result<Vec<String>, String> {
        let mut lacking = Vec::new();
        for p in self.paths.iter().filter(|p| !p.name.is_empty()) {
            if !holds(&p.path)? {
                lacking.push(p.name.clone());
            }
        }
        Ok(lacking)
    }

    /// Whether a glob filters, not only PATHs.
    pub fn globs(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Ascending disjoint id ranges of `files` holding every file a search
    /// keeps; None when unbounded. Err when a path it reads is refused.
    pub fn cover(&self, files: &FileTable) -> Result<Option<Vec<Range<usize>>>, String> {
        let includes: Option<Vec<&str>> = match self.includes {
            0 => None,
            _ => self
                .rules
                .iter()
                .filter(|r| !r.exclude)
                .map(|r| r.prefix.as_deref().filter(|p| !p.is_empty()))
                .collect(),
        };
        let mut prefixes = Vec::new();
        for root in self.roots() {
            let path = root.path.trim_end_matches('/');
            let below = match path {
                "" => String::new(),
                _ => format!("{path}/"),
            };
            match (&includes, self.shown(root)) {
                (Some(includes), Some(shown)) => {
                    for p in includes {
                        if let Some(rest) = p.strip_prefix(shown.as_str()) {
                            prefixes.push((format!("{below}{rest}"), false));
                        } else if shown.starts_with(p) {
                            prefixes.push((below.clone(), false));
                        }
                    }
                }
                _ => prefixes.push((below, false)),
            }
            if !path.is_empty() {
                prefixes.push((path.to_owned(), true));
            }
        }
        if prefixes.iter().any(|(p, _)| p.is_empty()) {
            return Ok(None);
        }
        let mut ranges: Vec<Range<usize>> = Vec::with_capacity(prefixes.len());
        for (p, exact) in &prefixes {
            let lo = files.partition_point(0..files.len(), |f| f < p.as_str())?;
            let hi = match exact {
                true => lo + usize::from(files.path(lo)? == Some(p.as_str())),
                false => files.partition_point(lo..files.len(), |f| f.starts_with(p.as_str()))?,
            };
            if lo < hi {
                ranges.push(lo..hi);
            }
        }
        ranges.sort_unstable_by_key(|r| r.start);
        let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for r in ranges {
            match out.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => out.push(r),
            }
        }
        Ok(Some(out))
    }

    /// What `seen` puts before every path below `root`; None when that
    /// depends on the path.
    fn shown(&self, root: &SearchPath) -> Option<String> {
        if root.name.is_empty() {
            return Some(String::new());
        }
        let mut s = String::new();
        join(&root.name, "", &mut s);
        let s = s.strip_prefix("./").unwrap_or(&s);
        if self.cwd.is_empty() {
            return Some(s.to_owned());
        }
        match s.strip_prefix(self.cwd.as_str()) {
            Some(r) => Some(r.strip_prefix('/').unwrap_or(r).to_owned()),
            None if self.cwd.starts_with(s) && !(s.is_empty() && self.cwd.starts_with('/')) => None,
            None => Some(s.to_owned()),
        }
    }

    fn roots(&self) -> &[SearchPath] {
        static ROOT: [SearchPath; 1] = [SearchPath {
            path: String::new(),
            name: String::new(),
        }];
        match self.paths.is_empty() {
            true => &ROOT,
            false => &self.paths,
        }
    }

    /// The ids of `ids` a search keeps, in order. A path that is refused
    /// ends them, and its refusal goes to `failed`: it is never dropped
    /// as excluded.
    pub fn kept<'a>(
        &'a self,
        paths: &'a Paths<'_>,
        ids: impl Iterator<Item = usize> + 'a,
        failed: &'a mut Option<String>,
    ) -> impl Iterator<Item = usize> + 'a {
        let mut keep = self.keeper();
        ids.map_while(move |id| match paths.path(id) {
            Ok(path) => Some((id, path)),
            Err(e) => {
                *failed = Some(e);
                None
            }
        })
        .filter_map(move |(id, path)| path.is_some_and(&mut keep).then_some(id))
    }

    /// The positions of `rels`, paths from the root of files that no index
    /// holds, that a search keeps.
    /// Each comes with how many PATHs keep it.
    pub fn kept_of<'a>(&'a self, rels: &'a [String]) -> impl Iterator<Item = (usize, usize)> + 'a {
        let mut keep = self.keeper();
        (rels.iter().enumerate())
            .filter(move |(_, rel)| keep(rel))
            .map(move |(i, rel)| (i, self.copies(rel)))
    }

    /// Keep the items whose file a search keeps; Err, and every item kept,
    /// when a path is refused.
    pub fn retain<T>(
        &self,
        paths: &Paths<'_>,
        items: &mut Vec<T>,
        id: impl Fn(&T) -> usize,
    ) -> Result<(), String> {
        let mut keep = self.keeper();
        let mut failed = None;
        items.retain(|t| match (&failed, paths.path(id(t))) {
            (Some(_), _) => true,
            (None, Ok(path)) => path.is_some_and(&mut keep),
            (None, Err(e)) => {
                failed = Some(e);
                true
            }
        });
        failed.map_or(Ok(()), Err)
    }

    /// Whether a search has no live file to search; with a PATH it is never
    /// known to have none here. For a bounded cover only its indexed ids are
    /// considered, plus added docs.
    /// With `check`, the paths of a bounded cover's ids are checked first, as
    /// a search that nothing has checked the manifest for needs: one UTF-8
    /// pass over each range, not a decoding of each path. A cover that is
    /// not bounded (a search from the root) checks none up front: that pass
    /// would read the whole table on every miss.
    pub fn excludes_all(
        &self,
        paths: &Paths<'_>,
        check: bool,
        gone: impl Fn(usize) -> bool,
    ) -> Result<bool, String> {
        let files = paths.indexed();
        let cover = self.cover(files)?;
        let whole = 0..files.len();
        let covered = cover.as_deref().unwrap_or(std::slice::from_ref(&whole));
        if check && cover.is_some() {
            covered
                .iter()
                .try_for_each(|r| files.check_range(r.clone()))?;
        }
        if !self.paths.iter().all(|p| p.name.is_empty()) {
            return Ok(false);
        }
        let globs = self.globs();
        let mut keep = self.keeper();
        for id in covered.iter().cloned().flatten() {
            if !gone(id) && (!globs || paths.path(id)?.is_some_and(&mut keep)) {
                return Ok(false);
            }
        }
        Ok(paths.added().all(|(id, path)| gone(id) || !keep(path)))
    }

    /// Whether a search covers the file at a path, remembering the last
    /// parent directory's verdict: paths in order share it.
    fn keeper(&self) -> impl FnMut(&str) -> bool + '_ {
        let roots = self.roots();
        let mut last: Option<(usize, String, bool)> = None;
        let mut hits = Vec::new();
        let mut buf = String::new();
        move |path: &str| {
            let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            roots.iter().enumerate().any(|(i, root)| {
                let Some(rest) = below(&root.path, path) else {
                    return path == root.path.trim_end_matches('/');
                };
                let open = match &last {
                    Some((j, dir, open)) if *j == i && dir == parent => *open,
                    _ => {
                        let open = self.open(root, parent, &mut hits, &mut buf);
                        last = Some((i, parent.to_owned(), open));
                        open
                    }
                };
                open && self.admits(root, rest, &mut hits, &mut buf)
            })
        }
    }

    /// `path` as rg prints it: under the first of the PATHs that keeps it.
    pub fn printed<'p>(&self, path: &'p str) -> Cow<'p, str> {
        let (mut hits, mut buf) = (Vec::new(), String::new());
        let mut holding = self.paths.iter().filter_map(|p| {
            let rest = below(&p.path, path);
            (rest.is_some() || path == p.path.trim_end_matches('/')).then_some((p, rest))
        });
        let mut next = holding.next();
        while let Some((root, rest)) = next {
            next = holding.next();
            let kept = |rest| {
                let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
                self.open(root, parent, &mut hits, &mut buf)
                    && self.admits(root, rest, &mut hits, &mut buf)
            };
            if next.is_none() || rest.is_none_or(kept) {
                let mut out = String::new();
                match rest {
                    Some(rest) => join(&root.name, rest, &mut out),
                    None => out.push_str(&root.name),
                }
                return Cow::Owned(out);
            }
        }
        Cow::Borrowed(path)
    }

    /// `path` as rg prints it under each PATH that keeps it, in PATH order:
    /// a file that several PATHs reach is searched once for each.
    pub fn names<'p>(&self, path: &'p str) -> Vec<Cow<'p, str>> {
        if !self.overlap {
            return vec![self.printed(path)];
        }
        let (mut hits, mut buf) = (Vec::new(), String::new());
        let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut out = Vec::new();
        for root in &self.paths {
            let rest = below(&root.path, path);
            if rest.is_none() && path != root.path.trim_end_matches('/') {
                continue;
            }
            if let Some(rest) = rest
                && !(self.open(root, parent, &mut hits, &mut buf)
                    && self.admits(root, rest, &mut hits, &mut buf))
            {
                continue;
            }
            let mut name = String::new();
            match rest {
                Some(rest) => join(&root.name, rest, &mut name),
                None => name.push_str(&root.name),
            }
            out.push(Cow::Owned(name));
        }
        if out.is_empty() {
            out.push(self.printed(path));
        }
        out
    }

    /// Whether a file may be reached by several PATHs.
    pub fn overlaps(&self) -> bool {
        self.overlap
    }

    /// How many names [`PathFilter::names`] gives `path`.
    pub fn copies(&self, path: &str) -> usize {
        match self.overlap {
            true => self.names(path).len(),
            false => 1,
        }
    }

    /// Whether no directory from below `root` down to `dir` is excluded.
    fn open(&self, root: &SearchPath, dir: &str, hits: &mut Vec<usize>, buf: &mut String) -> bool {
        let Some(rest) = below(&root.path, dir) else {
            return true;
        };
        let ends = rest.match_indices('/').map(|(i, _)| i);
        !ends
            .chain([rest.len()])
            .any(|end| self.decide(root, &rest[..end], true, hits, buf) == Some(false))
    }

    /// What the globs see of `rest` below `root`: rg's printed path less one
    /// `./`, then less the cwd.
    fn seen<'a>(&self, root: &SearchPath, rest: &'a str, buf: &'a mut String) -> &'a str {
        if root.name.is_empty() {
            return rest;
        }
        buf.clear();
        join(&root.name, rest, buf);
        let s = buf.strip_prefix("./").unwrap_or(buf);
        match s.strip_prefix(self.cwd.as_str()) {
            Some(r) if !self.cwd.is_empty() && s.contains('/') => r.strip_prefix('/').unwrap_or(r),
            _ => s,
        }
    }

    fn admits(
        &self,
        root: &SearchPath,
        rest: &str,
        hits: &mut Vec<usize>,
        buf: &mut String,
    ) -> bool {
        self.decide(root, rest, false, hits, buf)
            .unwrap_or(self.includes == 0)
    }

    /// The last glob matching `rest` below `root`: true to include.
    fn decide(
        &self,
        root: &SearchPath,
        rest: &str,
        dir: bool,
        hits: &mut Vec<usize>,
        buf: &mut String,
    ) -> Option<bool> {
        if self.rules.is_empty() {
            return None;
        }
        self.set.matches_into(self.seen(root, rest, buf), hits);
        hits.iter()
            .rev()
            .map(|&i| &self.rules[i])
            .find(|r| dir || !r.dir_only)
            .map(|r| !r.exclude)
    }
}

/// `path` below the directory `root`, `""` the root.
fn below<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return Some(path).filter(|p| !p.is_empty());
    }
    path.strip_prefix(root)?
        .strip_prefix('/')
        .filter(|r| !r.is_empty())
}

fn join(name: &str, rest: &str, out: &mut String) {
    out.push_str(name);
    if !name.is_empty() && !name.ends_with('/') {
        out.push('/');
    }
    out.push_str(rest);
}

/// A gitignore line as a glob, as rg reads `-g`; None for a blank or `#` line.
fn parse(line: &str) -> Option<(String, Rule)> {
    if line.starts_with('#') {
        return None;
    }
    let mut line = if line.ends_with("\\ ") {
        line
    } else {
        line.trim_end()
    };
    if line.is_empty() {
        return None;
    }
    let mut rule = Rule {
        exclude: false,
        dir_only: false,
        prefix: None,
    };
    let mut anchored = false;
    if line.starts_with("\\!") || line.starts_with("\\#") {
        line = &line[1..];
    } else {
        if let Some(rest) = line.strip_prefix('!') {
            rule.exclude = true;
            line = rest;
        }
        if let Some(rest) = line.strip_prefix('/') {
            anchored = true;
            line = rest;
        }
    }
    if let Some(rest) = line.strip_suffix('/') {
        rule.dir_only = true;
        line = rest.strip_suffix('\\').unwrap_or(rest);
    }
    let mut actual = line.to_owned();
    if !anchored && !line.contains('/') && !line.starts_with("**/") && line != "**" {
        actual.insert_str(0, "**/");
    }
    if actual.ends_with("/**") {
        actual.push_str("/*");
    }
    Some((actual, rule))
}

/// The literal text a glob starts with.
fn literal_prefix(glob: &str) -> String {
    let mut out = String::new();
    let mut chars = glob.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' | '[' | '{' => break,
            '\\' => match chars.next() {
                Some(c) => out.push(c),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
