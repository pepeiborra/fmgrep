//! A repository without git: where its work tree and git directories are,
//! what HEAD is, which file holds what, and the settings git would read.
//! Each is read from the files, as git does, so that a search runs no
//! git process for them.

use std::path::{Path, PathBuf};

/// What version control a repository is. Only git so far; another kind
/// (Sapling) is another variant with its own readers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Git,
}

/// A repository with a work tree: its top, its git directory and the
/// common git directory that linked work trees share.
#[derive(Clone, Debug)]
pub struct Repo {
    kind: Kind,
    top: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

/// What HEAD is: the ref it is on (none when detached) and the commit it
/// resolves to (none on an unborn branch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub name: Option<String>,
    pub id: Option<String>,
}

fn resolve(base: &Path, p: PathBuf) -> Option<PathBuf> {
    let p = if p.is_relative() { base.join(p) } else { p };
    std::fs::canonicalize(p).ok()
}

/// An environment variable as git reads it. HOME is the variable alone: on
/// Unix git has no other home to try, where gix-path falls back to the home
/// of the passwd entry, and an empty HOME is the root, as git puts `~/x` at
/// `"" + "/x"`. An empty `XDG_CONFIG_HOME` is unset.
fn git_env(name: &str) -> Option<std::ffi::OsString> {
    let value = match name {
        "HOME" if cfg!(unix) => std::env::var_os(name).map(|h| match h.is_empty() {
            // git puts `~/x` at `"" + "/x"`: an empty HOME is the root.
            true => "/".into(),
            false => h,
        }),
        _ => gix_path::env::var(name),
    }?;
    (name != "XDG_CONFIG_HOME" || !value.is_empty()).then_some(value)
}

/// The kinds of config file git reads before the repository's, in order. A git
/// whose installation config is its system file reads that one file, and not
/// `/etc/gitconfig` too.
fn global_kinds(system_is_installation: bool) -> Vec<gix_config::source::Kind> {
    use gix_config::source::Kind;
    match system_is_installation {
        true => vec![Kind::GitInstallation, Kind::Global],
        false => vec![Kind::GitInstallation, Kind::System, Kind::Global],
    }
}

/// Whether the search for the repository may leave the filesystem that the
/// directory is on: git stops at a mount point unless
/// `GIT_DISCOVERY_ACROSS_FILESYSTEM` is a true boolean.
fn across_filesystems(env: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>) -> bool {
    env("GIT_DISCOVERY_ACROSS_FILESYSTEM")
        .and_then(|v| gix_config::Boolean::try_from(v).ok())
        .is_some_and(|b| b.0)
}

impl Repo {
    /// The repository whose work tree holds `dir`, as git finds it from
    /// there: the nearest directory at or above it with a `.git` that is a
    /// git directory, or a file that points at one. None for a bare
    /// repository or no repository.
    pub fn discover(dir: &Path) -> Option<Repo> {
        Self::discover_with(dir, &mut gix_path::env::var)
    }

    fn discover_with(
        dir: &Path,
        env: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>,
    ) -> Option<Repo> {
        let dir = std::fs::canonicalize(dir).ok()?;
        let options = gix_discover::upwards::Options {
            cross_fs: across_filesystems(env),
            ..Default::default()
        };
        let (path, _) = gix_discover::upwards_opts(&dir, options).ok()?;
        let (git_dir, top) = path.into_repository_and_work_tree_directories();
        let git_dir = resolve(&dir, git_dir)?;
        let top = resolve(&dir, top?)?;
        let common = gix_discover::path::from_plain_file(&git_dir.join("commondir"))
            .and_then(Result::ok)
            .and_then(|p| resolve(&git_dir, p))
            .unwrap_or_else(|| git_dir.clone());
        Some(Repo {
            kind: Kind::Git,
            top,
            git_dir,
            common_dir: common,
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The top of the work tree, canonical.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// The git directory of this work tree.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The path of `name` in the git directory, as `git rev-parse
    /// --git-path name` says: in this work tree's git directory for what
    /// each work tree has (`HEAD`, `index`, `config.worktree`, `logs/HEAD`,
    /// `info/sparse-checkout`, the refs of bisect, worktree and rewritten);
    /// in the common one for the rest.
    pub fn path(&self, name: &str) -> PathBuf {
        let under =
            |dir: &str| name == dir || name.strip_prefix(dir).is_some_and(|r| r.starts_with('/'));
        let shared = under("refs")
            && !["refs/bisect", "refs/worktree", "refs/rewritten"]
                .iter()
                .any(|d| under(d))
            || under("logs")
                && !under("logs/HEAD")
                && ![
                    "logs/refs/bisect",
                    "logs/refs/worktree",
                    "logs/refs/rewritten",
                ]
                .iter()
                .any(|d| under(d))
            || under("info") && name != "info/sparse-checkout"
            || [
                "objects",
                "hooks",
                "branches",
                "lost-found",
                "modules",
                "remotes",
                "svn",
                "worktrees",
            ]
            .iter()
            .any(|d| under(d))
            || ["config", "packed-refs", "shallow"].contains(&name);
        let dir = if shared {
            &self.common_dir
        } else {
            &self.git_dir
        };
        dir.join(name)
    }

    /// The directory that holds the refs and objects of every work tree.
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    pub(crate) fn hash_kind(&self) -> gix_hash::Kind {
        let file = gix_config::File::from_path_no_includes(
            self.common_dir.join("config"),
            gix_config::Source::Local,
        );
        let format = file.ok().and_then(|f| f.string("extensions.objectformat"));
        match format.as_deref().map(|f| &**f) {
            Some(f) if f == b"sha256" as &[u8] => gix_hash::Kind::Sha256,
            _ => gix_hash::Kind::Sha1,
        }
    }

    /// Whether the refs are in reftable tables, which are not read here.
    pub fn is_reftable(&self) -> bool {
        self.common_dir.join("reftable").is_dir()
    }

    /// HEAD, read from the loose and packed refs. An error for a layout it
    /// cannot read (reftable).
    pub fn head(&self) -> Result<Head, String> {
        use gix_ref::Target;
        if self.is_reftable() {
            return Err("the refs are in reftable tables".to_owned());
        }
        let store = gix_ref::file::Store::for_linked_worktree(
            self.git_dir.clone(),
            self.common_dir.clone(),
            self.hash_kind(),
        );
        let cannot = |e: &dyn std::fmt::Display| format!("cannot read HEAD ({e})");
        let mut r = store.find("HEAD").map_err(|e| cannot(&e))?;
        let mut name = None;
        // A chain of symbolic refs ends after a few steps.
        for _ in 0..8 {
            match r.target.clone() {
                Target::Symbolic(next) => {
                    // The branch is where the chain ends, as `rev-parse
                    // --symbolic-full-name HEAD` says, not its first link.
                    name = Some(next.to_string());
                    match store.try_find(next.as_ref()).map_err(|e| cannot(&e))? {
                        Some(found) => r = found,
                        None => return Ok(Head { name, id: None }),
                    }
                }
                Target::Object(id) => {
                    return Ok(Head {
                        name,
                        id: Some(id.to_string()),
                    });
                }
            }
        }
        Err("HEAD points through too many refs".to_owned())
    }

    /// The ref HEAD is on, asked of git, for a HEAD that [`Self::head`] cannot
    /// read: the refs in reftable tables, or a HEAD file that git accepts and
    /// gix-ref does not (`ref: refs/heads/main` and a space). None when
    /// HEAD is detached or git fails.
    pub fn branch_from_git(&self) -> Option<String> {
        crate::git(&self.top, &["symbolic-ref", "--quiet", "HEAD"])
            .and_then(crate::line)
            .ok()
    }

    /// The settings git reads here, as `git config --list --show-origin
    /// -z` prints them: `file:<path>`, then `<key>\n<value>` (a key with
    /// no `=` has no newline), for each setting; the system, global,
    /// repository and work tree files, with their includes (`includeIf`
    /// too). The environment's `GIT_CONFIG_COUNT` and the like are not
    /// read, as git is run without them.
    pub fn listed(&self) -> Result<Vec<u8>, String> {
        self.listed_with(&mut git_env)
    }

    fn listed_with(
        &self,
        env: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Vec<u8>, String> {
        // Git runs in the top of the work tree: a path that these variables
        // give and that is relative is under it.
        let mut env = |name: &str| {
            let value = env(name)?;
            let under_top = matches!(
                name,
                "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "XDG_CONFIG_HOME"
            ) && Path::new(&value).is_relative()
                && !value.is_empty();
            Some(match under_top {
                true => self.top.join(value).into_os_string(),
                false => value,
            })
        };
        // The branch that an `onbranch` include tests is in the ref tables.
        if self.is_reftable() {
            return crate::git(&self.top, &["config", "--list", "--show-origin", "-z"]);
        }
        let Ok(config) = self.config_from_files(&mut env) else {
            // A file that gix-config refuses and git reads (a lone CR ends a
            // line for git): git says, and fails if it cannot read it either.
            return crate::git(&self.top, &["config", "--list", "--show-origin", "-z"]);
        };
        // The files of one section's paths come in the order of the paths in
        // git; they do not here (see `has_several_include_paths`).
        if has_several_include_paths(&config) {
            return crate::git(&self.top, &["config", "--list", "--show-origin", "-z"]);
        }
        Ok(list(&config))
    }

    /// The settings that git reads here, from the files.
    fn config_from_files(
        &self,
        env: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>,
    ) -> Result<gix_config::File, String> {
        use gix_config::file::includes::{self, conditional};
        use gix_config::file::init::Options;
        let cannot = |e: &dyn std::fmt::Debug| format!("cannot read the git settings ({e:?})");
        let head = match self.head() {
            Ok(head) => head.name,
            Err(_) => self.branch_from_git(),
        };
        let branch = head.and_then(|n| gix_ref::FullName::try_from(n).ok());
        // Git compares `gitdir:~/` with the real path of its git directory, so
        // it expands `~` to the real path of HOME.
        let home = env("HOME")
            .map(PathBuf::from)
            .map(|h| std::fs::canonicalize(&h).unwrap_or(h));
        let options = Options {
            includes: includes::Options::follow(
                gix_config::path::interpolate::Context {
                    home_dir: home.as_deref(),
                    ..Default::default()
                },
                conditional::Context {
                    git_dir: Some(&self.git_dir),
                    branch_name: branch.as_ref().map(|b| b.as_ref()),
                },
            ),
            ..Default::default()
        };
        let local = |dir: &Path, name: &str, source| {
            let mut file = gix_config::File::from_path_no_includes(dir.join(name), source)
                .map_err(|e| cannot(&e))?;
            file.resolve_includes(options).map_err(|e| cannot(&e))?;
            Ok::<_, String>(file)
        };
        let metas = global_kinds(gix_path::env::installation_config_is_system())
            .into_iter()
            .flat_map(|kind| kind.sources())
            .filter_map(|source| {
                let path = source.storage_location(env).filter(|p| p.is_file())?;
                Some(gix_config::file::Metadata::from(*source).at(path))
            });
        let no_follow = Options {
            includes: includes::Options::no_follow(),
            ..Default::default()
        };
        let mut all = gix_config::File::from_paths_metadata(metas, no_follow)
            .map_err(|e| cannot(&e))?
            .unwrap_or_default();
        let repo = gix_config::File::from_path_no_includes(
            self.common_dir.join("config"),
            gix_config::Source::Local,
        )
        .map_err(|e| cannot(&e))?;
        let worktree = repo.boolean("extensions.worktreeConfig");
        all.append(repo).map_err(|e| cannot(&e))?;
        // Resolve once after appending repository config so global includes are
        // not duplicated and global `hasconfig:remote.*.url:` sees remotes.
        all.resolve_includes(options).map_err(|e| cannot(&e))?;
        // Git reads the file when it is there, and goes on when it is not.
        if let (Ok(Some(true)), true) = (worktree, self.git_dir.join("config.worktree").exists()) {
            let own = local(
                &self.git_dir,
                "config.worktree",
                gix_config::Source::Worktree,
            )?;
            all.append(own).map_err(|e| cannot(&e))?;
        }
        Ok(all)
    }
}

/// The system config file git reads, even when it is missing; none with
/// `GIT_CONFIG_NOSYSTEM`. As `git var GIT_CONFIG_SYSTEM`.
///
/// For a git built with a prefix of its own whose system file does not
/// exist yet, gix-path cannot see that prefix, so this is `/etc/gitconfig`
/// and the creation of the real file is not seen.
pub fn system_config() -> Option<PathBuf> {
    system_config_with(&mut gix_path::env::var)
}

fn system_config_with(env: &mut dyn FnMut(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    use gix_config::Source;
    // A git built with a prefix of its own (Homebrew) reads the system file
    // of that prefix, not `/etc/gitconfig`.
    let source = match gix_path::env::installation_config_is_system() {
        true => Source::GitInstallation,
        false => Source::System,
    };
    source.storage_location(env)
}

/// The system attributes file, even when it is missing; none with
/// `GIT_ATTR_NOSYSTEM`. As `git var GIT_ATTR_SYSTEM`: `gitattributes`
/// beside the system config file of the git installation.
pub fn system_attributes() -> Option<PathBuf> {
    let off = std::env::var("GIT_ATTR_NOSYSTEM").ok();
    if off.is_some_and(|v| {
        !matches!(
            v.to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    }) {
        return None;
    }
    let etc = gix_path::env::installation_config()
        .filter(|_| gix_path::env::installation_config_is_system())
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| gix_path::env::system_prefix().map(|p| p.join("etc")))?;
    Some(etc.join("gitattributes"))
}

/// For each key of `section`, in order, whether it has no `=`.
fn implicit_keys(section: &gix_config::file::SectionRef<'_>) -> Option<Vec<bool>> {
    use gix_config::parse::{EventRef, Events};
    let text = section.to_bstring();
    let events = Events::from_bytes(&text, None).ok()?;
    let mut flags = Vec::new();
    // Set after a key until its `=`, or the event that shows there is none.
    let mut open = false;
    for event in events.iter() {
        match event {
            EventRef::Whitespace(_) => {}
            EventRef::KeyValueSeparator => {
                if std::mem::take(&mut open) {
                    flags.push(false);
                }
            }
            event => {
                if std::mem::take(&mut open) {
                    flags.push(true);
                }
                open = matches!(event, EventRef::SectionValueName(_));
            }
        }
    }
    if open {
        flags.push(true);
    }
    Some(flags)
}

/// Whether an `include` or `includeIf` section has more than one `path`. The
/// files that gix-config includes for it land one after the other right
/// below the section, so those of the later paths come first, where git reads
/// the files in the order of their paths, and the last setting wins.
fn has_several_include_paths(file: &gix_config::File) -> bool {
    file.sections().any(|section| {
        let name = section.header().name();
        (name.eq_ignore_ascii_case(b"include") || name.eq_ignore_ascii_case(b"includeif"))
            && section.body().values("path").len() > 1
    })
}

/// `file` as `git config --list --show-origin -z` prints it.
fn list(file: &gix_config::File) -> Vec<u8> {
    let mut out = Vec::new();
    for section in file.sections() {
        let Some(path) = section.meta().path.as_ref() else {
            continue;
        };
        let header = section.header();
        let mut prefix = header.name().to_string().to_ascii_lowercase();
        if let Some(sub) = header.subsection_name() {
            prefix = format!("{prefix}.{sub}");
        }
        let record = |out: &mut Vec<u8>, name: &str, value: Option<&[u8]>| {
            out.extend(b"file:");
            out.extend(path.display().to_string().as_bytes());
            out.push(0);
            out.extend(format!("{prefix}.{}", name.to_ascii_lowercase()).as_bytes());
            if let Some(value) = value {
                out.push(b'\n');
                out.extend(value);
            }
            out.push(0);
        };
        // A key with no `=` is printed with no value, where it is: it reads as
        // an empty value, and as a `true` where it is the last of its name.
        let pairs: Vec<(String, Vec<u8>)> = section
            .body()
            .into_iter()
            .map(|(k, v)| (k, v.to_vec()))
            .collect();
        let implicit = implicit_keys(&section).filter(|flags| flags.len() == pairs.len());
        for (i, (name, value)) in pairs.iter().enumerate() {
            let implicit = match &implicit {
                Some(flags) => flags[i],
                None => {
                    let last = !pairs[i + 1..]
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case(name));
                    last && value.is_empty()
                        && section
                            .body()
                            .value_implicit(name)
                            .is_some_and(|v| v.is_none())
                }
            };
            record(&mut out, name, (!implicit).then_some(value.as_slice()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{git, line};

    fn init(top: &Path) {
        git(top, &["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com")] {
            git(top, &["config", k, v]).unwrap();
        }
    }

    fn commit(top: &Path, file: &str) -> String {
        std::fs::write(top.join(file), file).unwrap();
        git(top, &["add", "."]).unwrap();
        git(top, &["commit", "-q", "-m", file]).unwrap();
        line(git(top, &["rev-parse", "HEAD"]).unwrap()).unwrap()
    }

    /// The repository a directory is in, and where its files are, are what
    /// git says, from the top, a subdirectory and a linked work tree.
    #[test]
    fn layout_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let main = std::fs::canonicalize(tmp.path()).unwrap().join("main");
        std::fs::create_dir(&main).unwrap();
        init(&main);
        commit(&main, "a");
        std::fs::create_dir(main.join("d")).unwrap();
        let linked = main.parent().unwrap().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "b", linked.to_str().unwrap()],
        )
        .unwrap();
        let names = [
            "HEAD",
            "index",
            "config",
            "config.worktree",
            "packed-refs",
            "info/exclude",
            "info/attributes",
            "info/sparse-checkout",
            "refs/heads/main",
            "refs/bisect/x",
            "refs/worktree/y",
            "refs/rewritten",
            "logs/HEAD",
            "logs/refs/heads/main",
            "ORIG_HEAD",
            "objects/pack",
            "hooks/pre-commit",
            "shallow",
            "reftable/tables.list",
        ];
        for dir in [main.clone(), main.join("d"), linked.clone()] {
            let repo = Repo::discover(&dir).expect("a repository");
            let top = line(git(&dir, &["rev-parse", "--show-toplevel"]).unwrap()).unwrap();
            assert_eq!(repo.top(), std::fs::canonicalize(top).unwrap());
            assert_eq!(repo.kind(), Kind::Git);
            for name in names {
                let said = line(git(&dir, &["rev-parse", "--git-path", name]).unwrap()).unwrap();
                let mut said_path = PathBuf::new();
                for part in dir.join(&said).components() {
                    match part {
                        std::path::Component::ParentDir => {
                            said_path.pop();
                        }
                        std::path::Component::CurDir => {}
                        part => said_path.push(part),
                    }
                }
                assert_eq!(repo.path(name), said_path, "{name} from {}", dir.display());
            }
        }
        assert!(Repo::discover(tmp.path()).is_none(), "no repository above");
    }

    /// HEAD is what `git rev-parse` says on a loose ref, a packed one, a
    /// detached HEAD, an unborn branch and a linked work tree.
    #[test]
    fn head_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let main = std::fs::canonicalize(tmp.path()).unwrap();
        init(&main);
        let said = |dir: &Path| {
            let id = git(dir, &["rev-parse", "-q", "--verify", "HEAD"]).ok();
            let name = git(dir, &["symbolic-ref", "-q", "HEAD"]).ok();
            Head {
                name: name.map(|n| line(n).unwrap()),
                id: id.map(|i| line(i).unwrap()),
            }
        };
        assert_eq!(
            Repo::discover(&main).unwrap().head().unwrap(),
            said(&main),
            "unborn"
        );
        let id = commit(&main, "a");
        assert_eq!(
            Repo::discover(&main).unwrap().head().unwrap(),
            said(&main),
            "loose"
        );
        git(&main, &["pack-refs", "--all"]).unwrap();
        assert!(!main.join(".git/refs/heads/main").exists());
        let head = Repo::discover(&main).unwrap().head().unwrap();
        assert_eq!(head, said(&main), "packed");
        assert_eq!(head.id.as_deref(), Some(id.as_str()));
        let linked = main.join("linked");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "b", linked.to_str().unwrap()],
        )
        .unwrap();
        commit(&linked, "b");
        assert_eq!(
            Repo::discover(&linked).unwrap().head().unwrap(),
            said(&linked),
            "linked"
        );
        assert_eq!(
            Repo::discover(&main).unwrap().head().unwrap(),
            said(&main),
            "main"
        );
        git(&main, &["checkout", "-q", "--detach"]).unwrap();
        let head = Repo::discover(&main).unwrap().head().unwrap();
        assert_eq!(head, said(&main), "detached");
        assert_eq!(head.name, None);
    }

    /// `GIT_DISCOVERY_ACROSS_FILESYSTEM` is read as git reads a boolean.
    #[test]
    fn discovery_across_filesystems_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        for value in [
            "1", "0", "true", "false", "yes", "no", "on", "off", "TRUE", "", "2", "-1", "maybe",
        ] {
            let said = git(
                &top,
                &[
                    "-c",
                    &format!("x.y={value}"),
                    "config",
                    "--type=bool",
                    "x.y",
                ],
            )
            .ok()
            .map(|b| line(b).unwrap() == "true")
            .unwrap_or(false);
            let ours = across_filesystems(&mut |k| {
                (k == "GIT_DISCOVERY_ACROSS_FILESYSTEM").then(|| value.into())
            });
            assert_eq!(ours, said, "{value:?}");
        }
        assert!(!across_filesystems(&mut |_| None), "unset");
    }

    /// Where a mount point lies between the directory and its repository,
    /// git finds the repository only with `GIT_DISCOVERY_ACROSS_FILESYSTEM`,
    /// and so does `Repo::discover`.
    #[cfg(target_os = "macos")]
    #[test]
    fn discovery_stops_at_a_mount_point_as_git_does() {
        struct Mounted(PathBuf);
        impl Drop for Mounted {
            fn drop(&mut self) {
                let _ = std::process::Command::new("hdiutil")
                    .args(["detach", "-force", "-quiet"])
                    .arg(&self.0)
                    .output();
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir(&top).unwrap();
        init(&top);
        let mount = top.join("mnt");
        std::fs::create_dir(&mount).unwrap();
        let image = top.join("..").join("disk.dmg");
        let made = std::process::Command::new("hdiutil")
            .args([
                "create", "-quiet", "-size", "2m", "-fs", "HFS+", "-volname", "m",
            ])
            .arg(&image)
            .output();
        let attached = made.is_ok_and(|o| o.status.success())
            && std::process::Command::new("hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .output()
                .is_ok_and(|o| o.status.success());
        if !attached {
            eprintln!("skipped: hdiutil cannot attach a disk image here");
            return;
        }
        let _mounted = Mounted(mount.clone());
        let sub = mount.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let sub = std::fs::canonicalize(sub).unwrap();
        for across in [false, true] {
            let said = crate::git_with_input(
                &sub,
                &["rev-parse", "--show-toplevel"],
                &[(
                    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
                    if across { "1" } else { "0" },
                )],
                b"",
            )
            .ok()
            .map(|t| std::fs::canonicalize(line(t).unwrap()).unwrap());
            let ours = Repo::discover_with(&sub, &mut |k| {
                (k == "GIT_DISCOVERY_ACROSS_FILESYSTEM" && across).then(|| "1".into())
            })
            .map(|r| r.top().to_path_buf());
            assert_eq!(ours, said, "across {across}");
            assert_eq!(said.is_some(), across, "git across {across}");
        }
    }

    /// HEAD of a SHA-256 repository is what git says: the ids are 64 digits,
    /// read from loose and packed refs.
    #[test]
    fn head_of_a_sha256_repository_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(
            &top,
            &["init", "-q", "-b", "main", "--object-format=sha256"],
        )
        .unwrap();
        for (k, v) in [("user.name", "t"), ("user.email", "t@example.com")] {
            git(&top, &["config", k, v]).unwrap();
        }
        let id = commit(&top, "a");
        assert_eq!(id.len(), 64, "a SHA-256 id");
        for packed in [false, true] {
            if packed {
                git(&top, &["pack-refs", "--all"]).unwrap();
            }
            let said = Head {
                name: Some(line(git(&top, &["symbolic-ref", "-q", "HEAD"]).unwrap()).unwrap()),
                id: Some(line(git(&top, &["rev-parse", "HEAD"]).unwrap()).unwrap()),
            };
            let head = Repo::discover(&top).unwrap().head().unwrap();
            assert_eq!(head, said, "packed {packed}");
            assert_eq!(head.id.as_deref(), Some(id.as_str()));
        }
    }

    /// HEAD that reaches its branch through a chain of symbolic refs is on the
    /// branch where the chain ends, and an `onbranch` include tests that one.
    #[test]
    fn head_through_symbolic_refs_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        let id = commit(&top, "a");
        git(
            &top,
            &["symbolic-ref", "refs/heads/master", "refs/heads/main"],
        )
        .unwrap();
        git(&top, &["symbolic-ref", "HEAD", "refs/heads/master"]).unwrap();
        let said =
            line(git(&top, &["rev-parse", "--symbolic-full-name", "HEAD"]).unwrap()).unwrap();
        assert_eq!(said, "refs/heads/main");
        let repo = Repo::discover(&top).unwrap();
        assert_eq!(
            repo.head().unwrap(),
            Head {
                name: Some(said),
                id: Some(id)
            }
        );
        let file = top.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            text + "[includeIf \"onbranch:main\"]\n\tpath = branch\n",
        )
        .unwrap();
        std::fs::write(top.join(".git/branch"), "[x]\n\tb = on-main\n").unwrap();
        let theirs = git(&top, &["config", "--get", "x.b"]).unwrap();
        assert_eq!(line(theirs).unwrap(), "on-main");
        let ours = String::from_utf8(repo.listed().unwrap()).unwrap();
        assert!(ours.contains("x.b\non-main"), "{ours:?}");
    }

    /// The system file is where `git var GIT_CONFIG_SYSTEM` says, for a git
    /// of the Homebrew layout, whose system file is not `/etc/gitconfig`. The
    /// layout is found from the `git` on `PATH` once per process, so the
    /// check runs in this binary again, with such a git first on `PATH`.
    #[cfg(unix)]
    #[test]
    fn system_config_is_what_git_says_for_a_git_with_its_own_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let real = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .expect("git on PATH");
        let bin = root.join("hb/Cellar/git/2.54/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(root.join("hb/etc")).unwrap();
        let system = root.join("hb/etc/gitconfig");
        std::fs::write(&system, "[x]\n\tfrom-system = 1\n").unwrap();
        let wrapper = bin.join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nGIT_CONFIG_SYSTEM='{}' exec '{}' \"$@\"\n",
                system.display(),
                real.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let global = root.join("global");
        std::fs::write(&global, "").unwrap();
        let mut path_with = std::ffi::OsString::from(&bin);
        path_with.push(":");
        path_with.push(&path);
        let me = std::env::current_exe().unwrap();
        let out = std::process::Command::new(me)
            .args([
                "--exact",
                "repo::tests::system_config_child",
                "--ignored",
                "--nocapture",
            ])
            .env("PATH", path_with)
            .env("FMGREP_TEST_HOMEBREW_ROOT", &root)
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env_remove("GIT_CONFIG_SYSTEM")
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// The body of the check above, in the process whose `PATH` leads to the git
    /// of the Homebrew layout.
    #[cfg(unix)]
    #[test]
    #[ignore = "runs from system_config_is_what_git_says_for_a_git_with_its_own_prefix"]
    fn system_config_child() {
        let root = PathBuf::from(std::env::var_os("FMGREP_TEST_HOMEBREW_ROOT").unwrap());
        let said = line(git(&root, &["var", "GIT_CONFIG_SYSTEM"]).unwrap()).unwrap();
        assert_eq!(said, root.join("hb/etc/gitconfig").to_str().unwrap());
        assert_eq!(system_config(), Some(PathBuf::from(said)));
    }

    /// Several paths in one `include` or `includeIf` section are read in the
    /// order they are written, so the last one wins, as in git.
    #[test]
    fn several_include_paths_are_read_in_order_as_git_does() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        let file = top.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap();
        let config = format!(
            "[include]\n\tpath = A\n\tpath = B\n\
             [includeIf \"gitdir:{}/\"]\n\tpath = C\n\tpath = D\n",
            top.display()
        );
        std::fs::write(&file, text + &config).unwrap();
        for (name, body) in [
            ("A", "[core]\n\tautocrlf = true\n"),
            ("B", "[core]\n\tautocrlf = false\n"),
            ("C", "[x]\n\tc = 1\n"),
            ("D", "[x]\n\tc = 2\n"),
        ] {
            std::fs::write(top.join(".git").join(name), body).unwrap();
        }
        let here = format!("file:{}", top.join(".git").display());
        let pairs = |list: &[u8]| {
            let mut recs = crate::records(list);
            let mut out = Vec::new();
            while let (Some(origin), Some(setting)) = (recs.next(), recs.next()) {
                let origin = String::from_utf8_lossy(origin).replacen(&here, "file:.git", 1);
                if origin.starts_with("file:.git") {
                    out.push((origin, String::from_utf8_lossy(setting).into_owned()));
                }
            }
            out
        };
        let ours = pairs(&Repo::discover(&top).unwrap().listed().unwrap());
        let theirs = pairs(&git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap());
        assert_eq!(ours, theirs);
        let last = |list: &[(String, String)], key: &str| {
            list.iter()
                .rev()
                .find_map(|(_, s)| s.strip_prefix(key).map(str::to_owned))
        };
        assert_eq!(last(&ours, "core.autocrlf\n").as_deref(), Some("false"));
        assert_eq!(last(&ours, "x.c\n").as_deref(), Some("2"));
    }

    /// A `gitdir:~/` condition holds for a repository below HOME when HOME is
    /// a symlink, as it does for git.
    #[cfg(unix)]
    #[test]
    fn gitdir_below_a_home_that_is_a_symlink_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let real = root.join("real-home");
        let home = root.join("home");
        std::fs::create_dir_all(real.join("proj")).unwrap();
        std::os::unix::fs::symlink(&real, &home).unwrap();
        std::fs::write(
            real.join(".gitconfig"),
            "[includeIf \"gitdir:~/proj/\"]\n\tpath = ~/inc.cfg\n",
        )
        .unwrap();
        std::fs::write(real.join("inc.cfg"), "[x]\n\tinc = 1\n").unwrap();
        let top = real.join("proj");
        init(&top);
        let global = home.join(".gitconfig");
        let theirs = crate::git_with_input(
            &top,
            &["config", "--list", "--show-origin", "-z"],
            &[
                ("HOME", home.to_str().unwrap()),
                ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ],
            b"",
        )
        .unwrap();
        let ours = Repo::discover(&top)
            .unwrap()
            .listed_with(&mut |k| match k {
                "HOME" => Some(home.as_os_str().to_owned()),
                "GIT_CONFIG_GLOBAL" => Some(global.as_os_str().to_owned()),
                "GIT_CONFIG_NOSYSTEM" => Some("1".into()),
                _ => gix_path::env::var(k),
            })
            .unwrap();
        // The file that git names is the symlinked path; the settings are the same.
        let settings = |list: &[u8]| {
            let mut recs = crate::records(list);
            let mut out = Vec::new();
            while let (Some(_), Some(setting)) = (recs.next(), recs.next()) {
                if setting.starts_with(b"x.") {
                    out.push(String::from_utf8_lossy(setting).into_owned());
                }
            }
            out
        };
        assert_eq!(settings(&theirs), ["x.inc\n1"]);
        assert_eq!(settings(&ours), settings(&theirs));
    }

    /// A HEAD file that git reads and gix-ref refuses (a space after the ref
    /// name) is on the branch git says, for an `onbranch:` include.
    #[test]
    fn a_head_that_only_git_reads_gives_its_branch_to_onbranch() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        commit(&top, "a");
        let file = top.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            text + "[includeIf \"onbranch:main\"]\n\tpath = branch\n",
        )
        .unwrap();
        std::fs::write(top.join(".git/branch"), "[x]\n\tb = on-main\n").unwrap();
        std::fs::write(top.join(".git/HEAD"), "ref: refs/heads/main \n").unwrap();
        let repo = Repo::discover(&top).unwrap();
        assert!(repo.head().is_err(), "gix-ref reads this HEAD");
        assert_eq!(
            line(git(&top, &["config", "--get", "x.b"]).unwrap()).unwrap(),
            "on-main"
        );
        assert_eq!(repo.branch_from_git().as_deref(), Some("refs/heads/main"));
        let ours = String::from_utf8(repo.listed().unwrap()).unwrap();
        assert!(ours.contains("x.b\non-main"), "{ours:?}");
    }

    /// The system file is read once. A git whose installation config is its
    /// system file (Homebrew's `<prefix>/etc/gitconfig`) does not read
    /// `/etc/gitconfig`; that file cannot be made here without root, so the
    /// kinds of file that are read are checked.
    #[test]
    fn a_git_with_its_own_prefix_does_not_read_etc_gitconfig() {
        use gix_config::source::Kind;
        let paths = |system_is_installation| {
            let mut env = |k: &str| (k == "HOME").then(|| "/home".into());
            global_kinds(system_is_installation)
                .iter()
                .flat_map(|kind| kind.sources())
                .filter(|s| s.kind() == Kind::System)
                .filter_map(|s| s.storage_location(&mut env))
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(true), Vec::<PathBuf>::new());
        assert_eq!(paths(false), [PathBuf::from("/etc/gitconfig")]);
        assert_eq!(global_kinds(true)[0], Kind::GitInstallation);
    }

    /// Runs the test `child` of this binary again, with `set` added to its
    /// environment and `unset` removed from it, for a check of what the
    /// process environment gives.
    #[cfg(unix)]
    fn rerun(child: &str, set: &[(&str, &Path)], unset: &[&str]) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", child, "--ignored", "--nocapture"]);
        for (k, v) in set {
            cmd.env(k, v);
        }
        for k in unset {
            cmd.env_remove(k);
        }
        let out = cmd.output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// The settings of `list`, without their origins.
    fn settings_of(list: &[u8]) -> Vec<String> {
        let mut recs = crate::records(list);
        let mut out = Vec::new();
        while let (Some(_), Some(setting)) = (recs.next(), recs.next()) {
            out.push(String::from_utf8_lossy(setting).into_owned());
        }
        out
    }

    /// With HOME unset git reads no global file of a home directory; the
    /// passwd entry's home is not looked up.
    #[cfg(unix)]
    #[test]
    fn an_unset_home_is_no_home_as_for_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        rerun(
            "repo::tests::unset_home_child",
            &[
                ("FMGREP_TEST_ROOT", &root),
                ("GIT_CONFIG_NOSYSTEM", Path::new("1")),
            ],
            &["HOME", "GIT_CONFIG_GLOBAL", "XDG_CONFIG_HOME"],
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs from an_unset_home_is_no_home_as_for_git"]
    fn unset_home_child() {
        let top = PathBuf::from(std::env::var_os("FMGREP_TEST_ROOT").unwrap());
        init(&top);
        assert!(git_env("HOME").is_none(), "a home from the passwd entry");
        let theirs = git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap();
        let ours = Repo::discover(&top).unwrap().listed().unwrap();
        assert_eq!(settings_of(&ours), settings_of(&theirs));
    }

    /// An empty HOME is the root for git: `.gitconfig` of the directory of the
    /// process is not read.
    #[cfg(unix)]
    #[test]
    fn an_empty_home_is_the_root_as_for_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(root.join("repo")).unwrap();
        std::fs::write(root.join("repo/.gitconfig"), "[x]\n\tcwd = 1\n").unwrap();
        rerun(
            "repo::tests::empty_home_child",
            &[
                ("FMGREP_TEST_ROOT", &root.join("repo")),
                ("HOME", Path::new("")),
                ("GIT_CONFIG_NOSYSTEM", Path::new("1")),
            ],
            &["GIT_CONFIG_GLOBAL", "XDG_CONFIG_HOME"],
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs from an_empty_home_is_the_root_as_for_git"]
    fn empty_home_child() {
        let top = PathBuf::from(std::env::var_os("FMGREP_TEST_ROOT").unwrap());
        init(&top);
        // The directory of the process holds a `.gitconfig` that git does not read.
        std::env::set_current_dir(&top).unwrap();
        let theirs = git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap();
        assert!(
            !settings_of(&theirs).contains(&"x.cwd\n1".to_owned()),
            "git does not read it"
        );
        let ours = Repo::discover(&top).unwrap().listed().unwrap();
        assert_eq!(settings_of(&ours), settings_of(&theirs));
    }

    /// An empty `XDG_CONFIG_HOME` is unset: `~/.config/git/config` is read.
    #[cfg(unix)]
    #[test]
    fn an_empty_xdg_config_home_is_unset_as_for_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("home/.config/git")).unwrap();
        std::fs::write(root.join("home/.config/git/config"), "[x]\n\txdg = 1\n").unwrap();
        std::fs::create_dir(root.join("repo")).unwrap();
        rerun(
            "repo::tests::empty_xdg_child",
            &[
                ("FMGREP_TEST_ROOT", &root.join("repo")),
                ("HOME", &root.join("home")),
                ("XDG_CONFIG_HOME", Path::new("")),
                ("GIT_CONFIG_NOSYSTEM", Path::new("1")),
            ],
            &["GIT_CONFIG_GLOBAL"],
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs from an_empty_xdg_config_home_is_unset_as_for_git"]
    fn empty_xdg_child() {
        let top = PathBuf::from(std::env::var_os("FMGREP_TEST_ROOT").unwrap());
        init(&top);
        let theirs = git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap();
        assert!(
            settings_of(&theirs).contains(&"x.xdg\n1".to_owned()),
            "git reads it"
        );
        let ours = Repo::discover(&top).unwrap().listed().unwrap();
        assert_eq!(settings_of(&ours), settings_of(&theirs));
    }

    /// A config file that git reads and gix-config refuses (a lone CR ends a
    /// line for git) is listed as git lists it.
    #[test]
    fn a_file_that_only_git_reads_is_listed_as_git_lists_it() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        let file = top.join(".git/config");
        let text = std::fs::read(&file).unwrap();
        std::fs::write(&file, [&text[..], b"[x]\r\ta = 1\r"].concat()).unwrap();
        let theirs = git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap();
        assert!(
            settings_of(&theirs).contains(&"x.a\n1".to_owned()),
            "git reads it"
        );
        let ours = Repo::discover(&top).unwrap().listed().unwrap();
        assert_eq!(ours, theirs);
    }

    /// A relative `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM` or `XDG_CONFIG_HOME` is under the top of
    /// the work tree, where git runs, and not under the directory of this
    /// process.
    #[test]
    fn a_relative_global_config_is_under_the_top_as_for_git() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let top = root.join("repo");
        std::fs::create_dir_all(top.join("xdg/git")).unwrap();
        init(&top);
        std::fs::write(top.join("g.cfg"), "[x]\n\tglobal = 1\n").unwrap();
        std::fs::write(top.join("xdg/git/config"), "[x]\n\txdg = 1\n").unwrap();
        std::fs::write(top.join("s.cfg"), "[x]\n\tsystem = 1\n").unwrap();
        for (global, xdg, system, key) in [
            (Some("g.cfg"), None, None, "x.global\n1"),
            (None, Some("xdg"), None, "x.xdg\n1"),
            (None, None, Some("s.cfg"), "x.system\n1"),
        ] {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(&top)
                .args(["config", "--list", "--show-origin", "-z"]);
            cmd.env("HOME", &root);
            cmd.env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("GIT_CONFIG_SYSTEM")
                .env_remove("GIT_CONFIG_NOSYSTEM")
                .env_remove("XDG_CONFIG_HOME");
            if system.is_none() {
                cmd.env("GIT_CONFIG_NOSYSTEM", "1");
            }
            for (name, value) in [
                ("GIT_CONFIG_GLOBAL", global),
                ("GIT_CONFIG_SYSTEM", system),
                ("XDG_CONFIG_HOME", xdg),
            ] {
                if let Some(value) = value {
                    cmd.env(name, value);
                }
            }
            let theirs = cmd.output().unwrap().stdout;
            assert!(
                settings_of(&theirs).contains(&key.to_owned()),
                "git reads {key:?}"
            );
            let ours = Repo::discover(&top)
                .unwrap()
                .listed_with(&mut |k| match k {
                    "HOME" => Some(root.as_os_str().to_owned()),
                    "GIT_CONFIG_NOSYSTEM" => system.is_none().then(|| "1".into()),
                    "GIT_CONFIG_GLOBAL" => global.map(Into::into),
                    "GIT_CONFIG_SYSTEM" => system.map(Into::into),
                    "XDG_CONFIG_HOME" => xdg.map(Into::into),
                    _ => gix_path::env::var(k),
                })
                .unwrap();
            assert_eq!(settings_of(&ours), settings_of(&theirs), "{key:?}");
        }
    }

    /// A key with no `=` is listed with no value wherever it is in its
    /// section, and a key with `=` and nothing after it with an empty value,
    /// as git prints them.
    #[test]
    fn keys_with_no_value_are_listed_as_git_lists_them() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        let file = top.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(
            &file,
            text + "[x]\n\tflag\n\tflag = no\n\tempty =\n\tempty\n\tother = 1\n\tlone\n\
                    \tmixed = a\n\tmixed\n\tmixed =\n",
        )
        .unwrap();
        let keys = |list: &[u8]| {
            let mut recs = crate::records(list);
            let mut out = Vec::new();
            while let (Some(origin), Some(setting)) = (recs.next(), recs.next()) {
                if origin.ends_with(b".git/config") && setting.starts_with(b"x.") {
                    out.push(String::from_utf8_lossy(setting).into_owned());
                }
            }
            out
        };
        let ours = keys(&Repo::discover(&top).unwrap().listed().unwrap());
        let theirs = keys(&git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap());
        assert_eq!(theirs.len(), 9, "{theirs:?}");
        assert_eq!(ours, theirs);
    }

    /// The settings read from the files are the settings git lists, with
    /// their keys, values and origin, for a repository's config, an include,
    /// a conditional include, a key with no `=`, a repeated key and a
    /// subsection.
    #[test]
    fn listed_is_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        init(&top);
        let config = format!(
            "[core]\n\tautocrlf = input\n\tsparsecheckout = false\n\tsparseCheckout\n\
             [Filter \"Up.x\"]\n\tClean = a b\n\tsmudge = \"q;\\\"r\"\n\
             [include]\n\tpath = inc\n\
             [includeIf \"gitdir:{}/\"]\n\tpath = cond\n\
             [includeIf \"onbranch:main\"]\n\tpath = branch\n\
             [includeIf \"onbranch:other\"]\n\tpath = never\n\
             [extensions]\n\tworktreeConfig = true\n",
            top.display()
        );
        let file = top.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text + &config).unwrap();
        for (name, body) in [
            ("inc", "[core]\n\teol = crlf\n"),
            ("cond", "[x]\n\ty = from-cond\n"),
            ("branch", "[x]\n\tb = on-main\n"),
            ("never", "[x]\n\tn = never\n"),
        ] {
            std::fs::write(top.join(".git").join(name), body).unwrap();
        }
        let ours = Repo::discover(&top).unwrap().listed().unwrap();
        let theirs = git(&top, &["config", "--list", "--show-origin", "-z"]).unwrap();
        let here = format!("file:{}", top.join(".git").display());
        let pairs = |list: &[u8]| {
            let mut recs = crate::records(list);
            let mut out = Vec::new();
            while let (Some(origin), Some(setting)) = (recs.next(), recs.next()) {
                let origin = String::from_utf8_lossy(origin);
                // Git prints the path as it is relative to where it ran.
                let origin = origin.replacen(&here, "file:.git", 1);
                if origin.starts_with("file:.git") {
                    out.push((origin, String::from_utf8_lossy(setting).into_owned()));
                }
            }
            out
        };
        let (ours, theirs) = (pairs(&ours), pairs(&theirs));
        assert!(ours.len() >= 9, "{ours:?}");
        assert_eq!(ours, theirs);
        assert!(ours.iter().any(|(_, s)| s.starts_with("x.b\n")), "onbranch");
        assert!(
            !ours.iter().any(|(_, s)| s.starts_with("x.n\n")),
            "onbranch other"
        );
    }

    #[test]
    fn global_includes_are_not_duplicated_and_see_repo_remotes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let top = root.join("repo");
        std::fs::create_dir(&top).unwrap();
        init(&top);
        let global = root.join("global.cfg");
        let inc = root.join("global-inc.cfg");
        let remote_inc = root.join("remote-inc.cfg");
        std::fs::write(&inc, "[x]\n\tg = 1\n").unwrap();
        std::fs::write(&remote_inc, "[x]\n\tr = from-remote\n").unwrap();
        std::fs::write(
            &global,
            "[include]\n\tpath = global-inc.cfg\n\
             [includeIf \"hasconfig:remote.*.url:https://example.com/**\"]\n\tpath = remote-inc.cfg\n",
        )
        .unwrap();
        git(
            &top,
            &["remote", "add", "origin", "https://example.com/a/b.git"],
        )
        .unwrap();

        let read_listed = || {
            let g = global.as_os_str().to_owned();
            Repo::discover(&top)
                .unwrap()
                .listed_with(&mut |k| match k {
                    "GIT_CONFIG_GLOBAL" => Some(g.clone()),
                    "GIT_CONFIG_NOSYSTEM" => Some("1".into()),
                    _ => gix_path::env::var(k),
                })
                .unwrap()
        };
        let here = format!("file:{}", top.join(".git").display());
        let pairs = |list: &[u8]| {
            let mut recs = crate::records(list);
            let mut out = Vec::new();
            while let (Some(origin), Some(setting)) = (recs.next(), recs.next()) {
                let origin = String::from_utf8_lossy(origin).replacen(&here, "file:.git", 1);
                out.push((origin, String::from_utf8_lossy(setting).into_owned()));
            }
            out
        };

        let ours = pairs(&read_listed());
        let gstr = global.to_str().unwrap();
        let theirs = pairs(
            &crate::git_with_input(
                &top,
                &["config", "--list", "--show-origin", "-z"],
                &[("GIT_CONFIG_GLOBAL", gstr), ("GIT_CONFIG_NOSYSTEM", "1")],
                b"",
            )
            .unwrap(),
        );
        assert_eq!(ours, theirs);
        assert_eq!(
            ours.iter().filter(|(_, s)| s == "x.g\n1").count(),
            1,
            "global [include] must not be resolved twice"
        );
        assert!(
            ours.iter().any(|(_, s)| s == "x.r\nfrom-remote"),
            "global hasconfig:remote.*.url must match repo remote"
        );

        git(
            &top,
            &["remote", "set-url", "origin", "https://other.example/a.git"],
        )
        .unwrap();
        let non_matching = pairs(&read_listed());
        assert!(
            !non_matching.iter().any(|(_, s)| s == "x.r\nfrom-remote"),
            "non-matching remote must not trigger hasconfig include"
        );
    }
}
