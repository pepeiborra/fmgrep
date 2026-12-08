//! The attributes of every tracked file, as git evaluates them: the
//! system and global attributes files, each directory's `.gitattributes`
//! in the work tree, and `info/attributes`, with macros (`binary`).

use std::path::PathBuf;

use crate::Repo;

/// The value of one attribute for one path, as `git check-attr` prints it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Value {
    #[default]
    Unspecified,
    /// `text`
    Set,
    /// `-text`
    Unset,
    /// `eol=crlf`
    Text(String),
}

impl Value {
    /// Whether it is the value `text`.
    pub fn is(&self, text: &str) -> bool {
        matches!(self, Value::Text(t) if t == text)
    }
}

/// The attributes by which git converts a file, for one path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Values {
    pub text: Value,
    pub eol: Value,
    pub crlf: Value,
    pub ident: Value,
    pub filter: Value,
    pub encoding: Value,
}

const NAMES: [&str; 6] = [
    "text",
    "eol",
    "crlf",
    "ident",
    "filter",
    "working-tree-encoding",
];

impl Values {
    fn slot(&mut self, name: &str) -> Option<&mut Value> {
        Some(match name {
            "text" => &mut self.text,
            "eol" => &mut self.eol,
            "crlf" => &mut self.crlf,
            "ident" => &mut self.ident,
            "filter" => &mut self.filter,
            "working-tree-encoding" => &mut self.encoding,
            _ => return None,
        })
    }

    fn is_unspecified(&self) -> bool {
        *self == Values::default()
    }
}

/// What to read, besides the work tree's `.gitattributes` files and
/// `info/attributes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Files {
    /// Also the system and the global attributes files.
    All,
    /// Not those: the files that a clone of the repository brings.
    Own,
}

impl Repo {
    /// The attributes file that `core.attributesFile` names in the settings
    /// `listed` (see [`Repo::listed`]), or the default one in the user's
    /// configuration directory. An error when the setting is not one this
    /// can tell (`~user/x`, `%(prefix)/x`): a missing file is not the same
    /// as one that is not read.
    pub fn attributes_file(listed: &[u8]) -> Result<Option<PathBuf>, String> {
        let values = crate::values(listed, "core.attributesfile");
        if values.last() == Some(&Some(b"".as_slice())) {
            return Ok(None);
        }
        let set =
            crate::path_of(&values).ok_or("cannot tell the file that core.attributesFile names")?;
        Ok(match set {
            Some(path) => Some(PathBuf::from(path)),
            None => Self::default_attributes_file(),
        })
    }

    /// The default attributes file, in the user's configuration directory.
    fn default_attributes_file() -> Option<PathBuf> {
        let mut env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        gix_path::env::xdg_config("attributes", &mut env)
    }

    /// [`Repo::attributes_file`], and where it cannot tell (`~user/x`,
    /// `%(prefix)/x`), what `git config --path` says. A last value of the
    /// form `:(optional)x` is not asked of git: `git config --path` skips
    /// it when `x` is missing and says an earlier value, where git's attributes
    /// code resets the setting and reads the default file.
    fn attributes_file_git_reads(&self, listed: &[u8]) -> Result<Option<PathBuf>, String> {
        let values = crate::values(listed, "core.attributesfile");
        if let Some(Some(rest)) = values
            .last()
            .map(|v| v.and_then(|v| v.strip_prefix(b":(optional)")))
        {
            return match crate::path_of(&[Some(rest)]) {
                Some(Some(path)) if self.top().join(&path).exists() => {
                    Ok(Some(PathBuf::from(path)))
                }
                Some(Some(_)) => Ok(Self::default_attributes_file()),
                _ => Self::attributes_file(listed),
            };
        }
        if let Ok(file) = Self::attributes_file(listed) {
            return Ok(file);
        }
        let args = ["config", "--path", "--get", "core.attributesfile"];
        let out = crate::command(self.top(), &args)
            .output()
            .map_err(crate::spawn_failed)?;
        match out.status.code() {
            Some(0) => Ok(Some(PathBuf::from(crate::line(out.stdout)?))),
            _ => Err(crate::failed(&out.stderr, out.status)),
        }
    }

    /// The path of `file` below the top, as bytes.
    fn rel_bytes<'a>(&self, file: &'a std::path::Path) -> Option<&'a [u8]> {
        let rel = file.strip_prefix(self.top()).ok()?;
        gix_path::os_str_into_bstr(rel.as_os_str())
            .ok()
            .map(|b| b.as_ref())
    }

    /// The blob that the index holds for `file`, a path below the top.
    fn indexed(&self, file: &std::path::Path) -> Option<Vec<u8>> {
        let rel = file.strip_prefix(self.top()).ok()?.to_str()?;
        crate::git(self.top(), &["cat-file", "blob", &format!(":{rel}")]).ok()
    }

    /// The attributes of the tracked files that have any of [`Values`]', in
    /// the index's order, evaluated from the files `files` says. `listed` is
    /// the settings, for `core.attributesFile` and `core.ignoreCase`.
    pub fn attributes(&self, listed: &[u8], files: Files) -> Result<Vec<(String, Values)>, String> {
        use gix_attributes::{Search, search::MetadataCollection};
        let cannot = |e: &dyn std::fmt::Display| format!("cannot read the attributes ({e})");
        let mut paths: Vec<Vec<u8>> = Vec::new();
        let mut dirs = std::collections::BTreeSet::from([Vec::new()]);
        self.tracked(|e| {
            if let Some(i) = e.path.iter().rposition(|&b| b == b'/') {
                let mut dir = &e.path[..i];
                while dirs.insert(dir.to_vec()) {
                    match dir.iter().rposition(|&b| b == b'/') {
                        Some(i) => dir = &dir[..i],
                        None => break,
                    }
                }
            }
            paths.push(e.path.to_vec());
            Ok(())
        })?;
        let mut collection = MetadataCollection::default();
        let mut buf = Vec::new();
        let globals: Vec<PathBuf> = match files {
            Files::All => [
                crate::system_attributes(),
                self.attributes_file_git_reads(listed)?.map(|p| {
                    if p.is_relative() {
                        self.top().join(p)
                    } else {
                        p
                    }
                }),
            ]
            .into_iter()
            .flatten()
            .collect(),
            Files::Own => Vec::new(),
        };
        let mut search = Search::new_globals(Vec::<PathBuf>::new(), &mut buf, &mut collection)
            .map_err(|e| cannot(&e))?;
        // Git reads a global file as it reads any other, and goes on
        // without one that it cannot read (it warns).
        for file in globals {
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            let bytes = as_git_reads(&bytes, true);
            search
                .add_patterns_buffer(&bytes, file, None, &mut collection, true)
                .map_err(|e| cannot(&e))?;
        }
        // The deeper a file, the higher its precedence; `info/attributes`
        // is above them all.
        let mut dirs: Vec<Vec<u8>> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| match d.is_empty() {
            true => 0,
            false => 1 + d.iter().filter(|&&b| b == b'/').count(),
        });
        // (file, is `info/attributes`): git takes macros from the top
        // `.gitattributes` and `info/attributes` only.
        let mut sources: Vec<(PathBuf, bool)> = Vec::new();
        for dir in dirs {
            let rel = gix_path::from_byte_slice(&dir)
                .map_err(|_| cannot(&"a directory name is not a path"))?;
            sources.push((self.top().join(rel).join(".gitattributes"), false));
        }
        sources.push((self.path("info/attributes"), true));
        for (file, info) in sources {
            let Ok(meta) = (if info {
                std::fs::metadata(&file)
            } else {
                std::fs::symlink_metadata(&file)
            }) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let (bytes, from_disk) = match std::fs::read(&file) {
                Ok(bytes) => (bytes, true),
                // git reads the index's copy of a file it cannot read.
                Err(e) if !info => match self.indexed(&file) {
                    Some(bytes) => (bytes, false),
                    // The index has no copy: git reads none, unless it holds
                    // the file unmerged (then it reads a stage), and so does
                    // not skip it.
                    None => {
                        let rel = self.rel_bytes(&file);
                        if paths.iter().any(|p| Some(p.as_slice()) == rel) {
                            return Err(cannot(&e));
                        }
                        continue;
                    }
                },
                Err(e) => return Err(cannot(&e)),
            };
            let bytes = as_git_reads(&bytes, from_disk);
            let root = (!info).then(|| self.top());
            let macros = info || file == self.top().join(".gitattributes");
            search
                .add_patterns_buffer(&bytes, file, root, &mut collection, macros)
                .map_err(|e| cannot(&e))?;
        }
        // A number (`1`) is a boolean that only git reads with certainty.
        let ignore_case = crate::values(listed, "core.ignorecase");
        let fold = match crate::bool_or_str(&ignore_case) {
            Some(value) => value == "true",
            None => {
                let args = [
                    "config",
                    "--type=bool-or-str",
                    "--default=false",
                    "--get",
                    "core.ignorecase",
                ];
                crate::line(crate::git(self.top(), &args)?)? == "true"
            }
        };
        let case = match fold {
            true => gix_glob::pattern::Case::Fold,
            false => gix_glob::pattern::Case::Sensitive,
        };
        let mut out = gix_attributes::search::Outcome::default();
        out.initialize_with_selection(&collection, NAMES);
        let mut found = Vec::new();
        for path in paths {
            out.reset();
            let rel = bstr::BStr::new(&path);
            if !search.pattern_matching_relative_path(rel, case, Some(false), &mut out) {
                continue;
            }
            let mut values = Values::default();
            for m in out.iter_selected() {
                use gix_attributes::StateRef;
                let value = match m.assignment.state {
                    StateRef::Set => Value::Set,
                    StateRef::Unset => Value::Unset,
                    StateRef::Value(v) => Value::Text(v.as_bstr().to_string()),
                    StateRef::Unspecified => Value::Unspecified,
                };
                if let Some(slot) = values.slot(m.assignment.name.as_str()) {
                    *slot = value;
                }
            }
            if !values.is_unspecified() {
                found.push((String::from_utf8_lossy(&path).into_owned(), values));
            }
        }
        Ok(found)
    }
}

/// What git reads of an attributes file: nothing of one of 100 MiB or
/// more, and none of its lines of 2048 bytes or more (git warns and skips
/// them). A line is measured as git measures it: without its `\n`, and, for
/// a file read from the disk (`from_disk`), without one `\r` before it and
/// without a byte order mark on the first line. A blob of the index is
/// measured as it is.
fn as_git_reads(bytes: &[u8], from_disk: bool) -> std::borrow::Cow<'_, [u8]> {
    const FILE: usize = 100 * 1024 * 1024;
    const LINE: usize = 2048;
    let long = |first: bool, line: &[u8]| {
        let mut line = line.strip_suffix(b"\n").unwrap_or(line);
        if from_disk {
            line = line.strip_suffix(b"\r").unwrap_or(line);
            if first {
                line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
            }
        }
        line.len() >= LINE
    };
    if bytes.len() >= FILE {
        return std::borrow::Cow::Borrowed(b"");
    }
    let lines = || bytes.split_inclusive(|&b| b == b'\n').enumerate();
    if !lines().any(|(i, l)| long(i == 0, l)) {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut kept = Vec::with_capacity(bytes.len());
    for (i, line) in lines() {
        if !long(i == 0, line) {
            kept.extend_from_slice(line);
        }
    }
    std::borrow::Cow::Owned(kept)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{git, git_with_input, records};

    fn write(top: &Path, name: &str, text: &str) {
        let path = top.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// What `git check-attr` says of each tracked file, as [`Values`], for
    /// those with any attribute.
    fn said(top: &Path) -> Vec<(String, Values)> {
        said_with(top, false)
    }

    fn said_with(top: &Path, own: bool) -> Vec<(String, Values)> {
        let files = git(top, &["ls-files", "-z"]).unwrap();
        let mut args = vec!["check-attr", "-z", "--stdin"];
        let mut before = Vec::new();
        let mut env = Vec::new();
        if own {
            before.extend(["-c", "core.attributesFile=/dev/null"]);
            env.push(("GIT_ATTR_NOSYSTEM", "1"));
        }
        before.append(&mut args);
        let mut args = before;
        args.extend(NAMES);
        let out = git_with_input(top, &args, &env, &files).unwrap();
        let fields: Vec<String> = records(&out)
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .collect();
        let mut found: Vec<(String, Values)> = Vec::new();
        for f in fields.chunks(3) {
            let value = match f[2].as_str() {
                "unspecified" => Value::Unspecified,
                "set" => Value::Set,
                "unset" => Value::Unset,
                v => Value::Text(v.to_owned()),
            };
            if found.last().is_none_or(|(p, _)| *p != f[0]) {
                found.push((f[0].clone(), Values::default()));
            }
            *found.last_mut().unwrap().1.slot(&f[1]).unwrap() = value;
        }
        found.retain(|(_, v)| !v.is_unspecified());
        found
    }

    /// The attributes read from the files are what `git check-attr` says,
    /// for nested files, a negated attribute, `binary`, a macro of a
    /// file's own, comments, a pattern that anchors to its directory, the
    /// info file above the tree's, a global file below it, and case.
    #[test]
    fn attributes_are_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        let global = top.parent().unwrap().join(format!(
            "global-{}",
            top.file_name().unwrap().to_string_lossy()
        ));
        write(&global, "attributes", "*.g text eol=lf\n*.both eol=lf\n");
        let path = global.join("attributes").display().to_string();
        git(&top, &["config", "core.attributesFile", &path]).unwrap();
        write(
            &top,
            ".gitattributes",
            "# a comment\n*.txt text\n*.crlf eol=crlf\n*.bin binary\n*.id ident\n*.enc working-tree-encoding=UTF-16\n*.f filter=up\n/top.only eol=crlf\n[attr]mine text eol=crlf\n*.m mine\n*.both eol=crlf\n",
        );
        write(&top, "a.txt", "");
        write(&top, "b.crlf", "");
        write(&top, "c.bin", "");
        write(&top, "d.id", "");
        write(&top, "e.enc", "");
        write(&top, "f.f", "");
        write(&top, "g.g", "");
        write(&top, "h.both", "");
        write(&top, "top.only", "");
        write(&top, "x.m", "");
        write(&top, "sub/top.only", "");
        write(&top, "sub/n.txt", "");
        write(
            &top,
            "sub/.gitattributes",
            "* -text\n*.txt !eol\n!*.crlf\n*.crlf eol=lf\nn.txt text=auto\n[attr]nested eol=crlf\n",
        );
        write(&top, "sub/y.crlf", "");
        // Git takes macros from the top file only: this one is ignored.
        write(
            &top,
            "sub/deep/.gitattributes",
            "*.crlf -text\n*.nest nested\n",
        );
        write(&top, "sub/deep/z.nest", "");
        write(&top, "sub/deep/z.crlf", "");
        write(&top, "sub/deep/z.txt", "");
        write(&top, "UPPER.TXT", "");
        write(
            &top,
            ".git/info/attributes",
            "a.txt -text\nsub/y.crlf eol=crlf\n",
        );
        git(&top, &["add", "-A"]).unwrap();
        let listed = crate::listed(&top).unwrap();
        let repo = Repo::discover(&top).unwrap();
        let ours = repo.attributes(&listed, Files::All).unwrap();
        let theirs = said(&top);
        assert!(theirs.len() >= 12, "{theirs:?}");
        assert_eq!(ours, theirs);
        // The files a clone brings, without the global and the system ones.
        let listed = crate::listed(&top).unwrap();
        let own = repo.attributes(&listed, Files::Own).unwrap();
        assert_eq!(own, said_with(&top, true), "own files");
        assert_ne!(own, theirs);
        git(&top, &["config", "core.attributesFile", "/dev/null"]).unwrap();
        let listed = crate::listed(&top).unwrap();
        assert_eq!(
            repo.attributes(&listed, Files::All).unwrap(),
            said(&top),
            "no global"
        );
        // Case folding: git folds with core.ignoreCase.
        for fold in ["true", "false"] {
            git(&top, &["config", "core.ignoreCase", fold]).unwrap();
            let listed = crate::listed(&top).unwrap();
            assert_eq!(
                repo.attributes(&listed, Files::All).unwrap(),
                said(&top),
                "ignorecase {fold}"
            );
        }
    }

    /// `core.ignoreCase` written as a number is a boolean to git: `1` folds
    /// the case of a pattern, as `true` does.
    #[test]
    fn a_numeric_ignore_case_folds_as_git_does() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, ".gitattributes", "*.TXT ident\n");
        write(&top, "id.txt", "");
        git(&top, &["add", "-A"]).unwrap();
        let repo = Repo::discover(&top).unwrap();
        for (fold, folds) in [("1", true), ("2", true), ("0", false), ("true", true)] {
            git(&top, &["config", "core.ignoreCase", fold]).unwrap();
            let listed = crate::listed(&top).unwrap();
            let ours = repo.attributes(&listed, Files::All).unwrap();
            assert_eq!(ours, said(&top), "ignorecase {fold}");
            assert_eq!(!ours.is_empty(), folds, "ignorecase {fold}");
        }
    }

    /// Git ignores a line of 2048 bytes or more: it neither applies nor
    /// overrides what the lines before it say.
    #[test]
    fn a_line_of_2048_bytes_is_ignored_as_git_ignores_it() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        let repo = Repo::discover(&top).unwrap();
        write(&top, "a.txt", "");
        write(&top, "b.rs", "");
        git(&top, &["add", "-A"]).unwrap();
        for width in [2046, 2047, 2048, 2049] {
            let pad = " ".repeat(width - "*.txt -ident".len());
            let text = format!("*.txt ident\n*.txt -ident{pad}\n*.rs ident{pad}\n");
            write(&top, ".gitattributes", &text);
            let listed = crate::listed(&top).unwrap();
            let ours = repo.attributes(&listed, Files::All).unwrap();
            assert_eq!(ours, said(&top), "a line of {width} bytes");
        }
        // git measures a line of a file without its CR and without a first-line
        // byte order mark.
        for width in [2046, 2047, 2048, 2049] {
            let pad = " ".repeat(width - "*.txt -ident".len());
            let crlf = format!("*.txt ident\r\n*.txt -ident{pad}\r\n*.rs ident{pad}\r\n");
            let bom = format!("\u{feff}*.txt -ident{pad}\n*.rs ident{pad}\n");
            for (kind, text) in [("CRLF", crlf), ("BOM", bom)] {
                write(&top, ".gitattributes", &text);
                let listed = crate::listed(&top).unwrap();
                let ours = repo.attributes(&listed, Files::All).unwrap();
                assert_eq!(ours, said(&top), "a line of {width} bytes, {kind}");
            }
        }
    }

    /// A global attributes file that git cannot read is skipped, with a
    /// warning; one with a line of 2048 bytes has that line skipped.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_global_file_is_skipped_as_git_skips_it() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, "a.txt", "");
        write(&top, ".gitattributes", "*.txt eol=lf\n");
        git(&top, &["add", "-A"]).unwrap();
        let global = top.join(".git/global-attributes");
        std::fs::write(&global, "*.txt ident\n").unwrap();
        git(
            &top,
            &[
                "config",
                "core.attributesFile",
                &global.display().to_string(),
            ],
        )
        .unwrap();
        let repo = Repo::discover(&top).unwrap();
        let listed = crate::listed(&top).unwrap();
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), said(&top));
        std::fs::set_permissions(&global, std::fs::Permissions::from_mode(0o000)).unwrap();
        let theirs = said(&top);
        assert_eq!(theirs[0].1.ident, Value::Unspecified, "git skips the file");
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), theirs);
        // A line of 2048 bytes of a global file is skipped too.
        std::fs::set_permissions(&global, std::fs::Permissions::from_mode(0o644)).unwrap();
        let long = format!("*.txt ident{}\n", " ".repeat(2048));
        std::fs::write(&global, long).unwrap();
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), said(&top));
    }

    /// `core.attributesFile` in a form that only git expands: `~user/x`,
    /// `%(prefix)/x`, an optional file that is missing.
    #[test]
    fn an_attributes_file_that_only_git_expands_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, "a.txt", "");
        write(&top, ".gitattributes", "*.txt eol=lf\n");
        git(&top, &["add", "-A"]).unwrap();
        let repo = Repo::discover(&top).unwrap();
        for form in [
            "~nobody/attrs",
            "%(prefix)/attrs",
            ":(optional)/nonexistent/attrs",
        ] {
            git(&top, &["config", "core.attributesFile", form]).unwrap();
            let listed = crate::listed(&top).unwrap();
            let ours = repo.attributes(&listed, Files::All);
            assert_eq!(ours, Ok(said(&top)), "{form}");
        }
        // An optional file that is missing, over an earlier value: git resets
        // the setting and reads the default file, not the earlier value.
        git(&top, &["config", "--unset-all", "core.attributesFile"]).unwrap();
        write(&top, "attrs", "*.txt ident\n");
        let earlier = top.join("attrs");
        git(
            &top,
            &[
                "config",
                "--add",
                "core.attributesFile",
                earlier.to_str().unwrap(),
            ],
        )
        .unwrap();
        git(
            &top,
            &[
                "config",
                "--add",
                "core.attributesFile",
                ":(optional)/nonexistent/attrs",
            ],
        )
        .unwrap();
        let listed = crate::listed(&top).unwrap();
        let ours = repo.attributes(&listed, Files::All);
        assert_eq!(
            ours,
            Ok(said(&top)),
            "an optional file over an earlier value"
        );
    }

    /// A `.gitattributes` that git cannot read in the work tree is read from
    /// the index: git warns and uses the blob.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_gitattributes_is_read_from_the_index() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, "sub/a.txt", "");
        write(&top, "sub/.gitattributes", "*.txt ident\n");
        git(&top, &["add", "-A"]).unwrap();
        write(&top, "sub/new/.gitattributes", "*.txt eol=lf\n");
        let repo = Repo::discover(&top).unwrap();
        let listed = crate::listed(&top).unwrap();
        for file in ["sub/.gitattributes", "sub/new/.gitattributes"] {
            std::fs::set_permissions(top.join(file), std::fs::Permissions::from_mode(0o000))
                .unwrap();
        }
        let theirs = said(&top);
        assert!(theirs[0].1.ident == Value::Set, "{theirs:?}");
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), theirs);
    }

    /// An unreadable `.gitattributes` that the index holds only unmerged has no
    /// copy to read (git reads its stage 2): the search refuses, it does not
    /// skip the file.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_unmerged_gitattributes_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, "sub/a.txt", "");
        write(&top, "sub/.gitattributes", "*.txt eol=lf\n");
        git(&top, &["add", "-A"]).unwrap();
        let blob = git_with_input(
            &top,
            &["hash-object", "-w", "--stdin"],
            &[],
            b"*.txt eol=lf\n",
        )
        .unwrap();
        let blob = String::from_utf8(blob).unwrap();
        let zero = "0".repeat(blob.trim().len());
        let stages = format!(
            "0 {zero}\tsub/.gitattributes\n\
             100644 {b} 1\tsub/.gitattributes\n\
             100644 {b} 2\tsub/.gitattributes\n\
             100644 {b} 3\tsub/.gitattributes\n",
            b = blob.trim()
        );
        git_with_input(
            &top,
            &["update-index", "--index-info"],
            &[],
            stages.as_bytes(),
        )
        .unwrap();
        let repo = Repo::discover(&top).unwrap();
        let listed = crate::listed(&top).unwrap();
        let file = top.join("sub/.gitattributes");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let ours = repo.attributes(&listed, Files::All);
        assert!(ours.is_err(), "{ours:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_relative_attributes_file_match_git() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        write(&top, "a.txt", "");
        write(&top, "rel.attrs", "*.txt eol=lf\n");
        write(&top, "wt-target", "*.txt -text\n");
        write(&top, "info-target", "a.txt ident\n");
        symlink(top.join("wt-target"), top.join(".gitattributes")).unwrap();
        symlink(top.join("info-target"), top.join(".git/info/attributes")).unwrap();
        git(&top, &["add", "-A"]).unwrap();
        git(&top, &["config", "core.attributesFile", "rel.attrs"]).unwrap();

        let listed = crate::listed(&top).unwrap();
        let repo = Repo::discover(&top).unwrap();
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), said(&top));

        git(&top, &["config", "core.attributesFile", ""]).unwrap();
        let listed = crate::listed(&top).unwrap();
        assert_eq!(repo.attributes(&listed, Files::All).unwrap(), said(&top));
    }
}
