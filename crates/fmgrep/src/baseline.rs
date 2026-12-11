//! A checkout's skip list, from git once, then from watchman. The first
//! search takes a token (the clock value that watchman returns for the
//! present moment; a later query can ask what changed since it), asks git
//! what differs from the served commit (the baseline), and saves both in
//! the record: a small file in the user's cache directory that stores the
//! token, the watchman socket and watch, and the paths found to differ. A
//! later search takes a new token, asks watchman what changed since the
//! old one, and adds that to the baseline, with no git run; unless one of
//! the files that decide what git says (a config, ignore or attributes
//! file outside the tree) moved, or a variable that chooses those files
//! changed, and then it asks git again. A commit, `git status` or `git
//! add` moves HEAD, a ref or the index without any of that: see [`since`].

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::checkout::{Held, Local, changes, converts, resolve, short, tracked_info};
use crate::diagnostic::Diagnostic;
use crate::filter::PathFilter;
use crate::source::cache::Inputs;
use crate::source::{Of, Remembered, remember, remembered, unsaid};
use crate::vcs;
use crate::wire::MAX_SKIP;

/// What runs once a warning that watchman cannot say prints: it keeps the
/// search after it quiet.
pub type Said = Option<Box<dyn FnOnce()>>;

/// The skip list of the checkout at `top` against the served commit
/// `commit`, and the files of it this client searches; or why the
/// checkout cannot be compared. A search that asked git says so only
/// once the client can search the files it lists. Where watchman cannot
/// say what changed, git is asked on every search, and the warning says so
/// once for each reason and served commit, until watchman answers (always
/// under `FMGREP_VERBOSE`): what keeps it quiet is returned, to run once
/// the warning prints. Its lines go to `left_out`, in the order found.
/// `filter` is the search's, for the note.
pub fn skip_list(
    top: &Path,
    commit: &str,
    filter: Option<&PathFilter>,
    left_out: &mut Vec<Diagnostic>,
) -> Result<(Vec<String>, Local, Said), String> {
    let of = Of::commit(commit);
    // Searches started together find no record and would all ask git: one
    // at a time asks (see [`Lock`]), and the others read what it saved.
    let record = crate::source::record_path(top);
    let seen = record.as_deref().map(stamp);
    let mut lock: Option<Lock> = None;
    let mut found = remembered(top, &of);
    let (token, why) = loop {
        let (token, why) = match found {
            Remembered::Since {
                token,
                baseline,
                inputs,
                changed,
            } => match since(top, &token, baseline, *inputs, changed, commit) {
                Ok((skip, inputs)) => {
                    if let Err(line) = remember(top, &of, token, skip.clone(), inputs, false) {
                        left_out.push(Diagnostic::Unsaved(line));
                    }
                    let local = resolve(top, &skip, commit, left_out)?;
                    let source = "watchman since the baseline";
                    left_out.extend(note(top, Some(&of), commit, source, &skip, &local, filter));
                    return Ok((skip, local, None));
                }
                Err(why) => (token, why),
            },
            Remembered::Fresh { token, why } => (token, why),
            Remembered::Cannot(why) => {
                let asked = Instant::now();
                let (skip, _) = changes(top, commit, Held::default(), left_out)?;
                let took = asked.elapsed();
                let local = resolve(top, &skip, commit, left_out)?;
                // Said once while the reason holds; git is asked every time.
                let said = unsaid(top, &of, &why);
                if said.is_some() || crate::verbose::verbose() {
                    left_out.push(Diagnostic::Warning(format!(
                        "watchman cannot say what changed ({why}); asked git what differs from the \
                         served commit {} (took {})",
                        short(commit),
                        crate::verbose::Us(took.as_secs_f64() * 1e6)
                    )));
                }
                let source = "git, as watchman cannot say";
                left_out.extend(note(top, None, commit, source, &skip, &local, filter));
                return Ok((skip, local, said));
            }
        };
        // Git is asked next. After the wait for the lock, or when another
        // search saved a record meanwhile, the record is read again.
        if lock.is_some() {
            break (token, why);
        }
        let held = Lock::take(record.as_deref(), left_out);
        let again = held.waited || record.as_deref().map(stamp) != seen;
        lock = Some(held);
        if !again {
            break (token, why);
        }
        found = remembered(top, &of);
    };
    // The inputs before git reads them: one that moves while git runs
    // makes the next search ask git again. Git lists its settings again
    // once it is done: when they differ, a file may have come to be listed
    // after the first list, and its stamp is in no list; no record is
    // saved.
    let asked = Instant::now();
    let listed = settings(top);
    let (git, exclude, index, moves) = git_inputs(top, &listed)?;
    let stamps = stamps(&inputs(top, &git));
    // What git said already: its listing, unless that failed or is empty.
    let held = Held {
        listed: Some(&listed[..]).filter(|l| !l.is_empty()),
        exclude: Some(&exclude),
    };
    let (skip, entries) = changes(top, commit, held, left_out)?;
    let same = settings(top) == listed;
    let took = asked.elapsed();
    if same {
        let inputs = Inputs {
            git,
            stamps,
            env: env(),
            index,
            moves,
            entries,
            settings: digest(&listed),
            prune: collect_prune(top, &token, Some(&exclude), &skip),
        };
        if let Err(line) = remember(top, &of, token, skip.clone(), inputs, true) {
            left_out.push(Diagnostic::Unsaved(line));
        }
    }
    let local = resolve(top, &skip, commit, left_out)?;
    let next = match same {
        true => "later searches ask watchman",
        false => "git's config files changed while git ran; the next search asks git again",
    };
    left_out.push(Diagnostic::Warning(format!(
        "asked git what differs from the served commit {} ({why}; took {}); {next}",
        short(commit),
        crate::verbose::Us(took.as_secs_f64() * 1e6)
    )));
    let source = "git, a new baseline";
    let saved = same.then_some(&of);
    left_out.extend(note(top, saved, commit, source, &skip, &local, filter));
    Ok((skip, local, None))
}

/// How long a search waits for another to finish asking git.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// The lock of a checkout's record: held while a search asks git, so that
/// searches started together ask once. It is an advisory lock (`flock`) on
/// the file of the record with `.lock` added, which stays: the kernel lets
/// go of the lock when the search ends, crashed or not. A search that
/// cannot take it, because the file cannot be opened or locked, or because
/// another holds it past [`LOCK_WAIT`], asks git as it did without it.
struct Lock {
    /// Whether the search had to wait for another to let go.
    waited: bool,
    /// The lock file, held until it drops.
    _file: Option<File>,
}

impl Lock {
    /// The lock of the record at `record`, waiting at most [`LOCK_WAIT`].
    /// Under `FMGREP_VERBOSE`, a note to `left_out` says why it is not held.
    fn take(record: Option<&Path>, left_out: &mut Vec<Diagnostic>) -> Self {
        Self::take_within(LOCK_WAIT, record, left_out)
    }

    /// [`take`], waiting at most `wait`. A holder that lets go wakes the
    /// waiter at once: it blocks in `flock` on a thread of its own, and the
    /// search waits for it with a timeout. A thread that gets the lock after
    /// the timeout finds no one to give it to, and lets go.
    fn take_within(wait: Duration, record: Option<&Path>, left_out: &mut Vec<Diagnostic>) -> Self {
        let mut held = Self {
            waited: false,
            _file: None,
        };
        let Some(record) = record else {
            return held;
        };
        let mut path = record.as_os_str().to_owned();
        path.push(".lock");
        let path = PathBuf::from(path);
        let mut say = |line: String| {
            if crate::verbose::verbose() {
                left_out.push(Diagnostic::Note(line));
            }
        };
        // Not truncated: it holds nothing, and is never written.
        let open = |path: &Path| {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true).truncate(false);
            options.open(path)
        };
        let file = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| open(&path));
        let file = match file {
            Ok(file) => file,
            Err(e) => {
                say(format!(
                    "cannot lock {} ({e}); asked git without it",
                    path.display()
                ));
                return held;
            }
        };
        match file.try_lock() {
            Ok(()) => {
                held._file = Some(file);
                return held;
            }
            Err(TryLockError::WouldBlock) => held.waited = true,
            Err(TryLockError::Error(e)) => {
                say(format!(
                    "cannot lock {} ({e}); asked git without it",
                    path.display()
                ));
                return held;
            }
        }
        let (send, receive) = std::sync::mpsc::channel();
        let blocked = std::thread::Builder::new().spawn(move || {
            let locked = file.lock();
            let _ = send.send((locked, file));
        });
        match blocked.map(|_| receive.recv_timeout(wait)) {
            Ok(Ok((Ok(()), file))) => held._file = Some(file),
            Ok(Ok((Err(e), _))) | Err(e) => say(format!(
                "cannot lock {} ({e}); asked git without it",
                path.display()
            )),
            Ok(Err(_)) => say(format!(
                "another search held {} for {} s; asked git as well",
                path.display(),
                wait.as_secs()
            )),
        }
        held
    }
}

/// The size and mtime of `path`, when it exists.
fn stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Under `FMGREP_VERBOSE`, the note: where the skip list `skip` of the
/// checkout at `top` came from (`source`), its size, the files of
/// `local` that the client searches for `filter` (those that its PATHs, globs
/// and cwd keep, as `--stats` counts them), the served commit `commit`,
/// and the record of `of`, when one is saved.
fn note(
    top: &Path,
    of: Option<&Of>,
    commit: &str,
    source: &str,
    skip: &[String],
    local: &Local,
    filter: Option<&PathFilter>,
) -> Option<Diagnostic> {
    if !crate::verbose::verbose() {
        return None;
    }
    let record = of
        .and_then(|_| crate::source::record_path(top))
        .map_or_else(|| "none".to_owned(), |p| p.display().to_string());
    let (n, bytes) = match filter {
        Some(f) => (f.kept_of(&local.files)).fold((0, 0), |(n, b), (i, k)| {
            (n + k, b + local.lens[i] * k as u64)
        }),
        None => (local.files.len(), local.bytes),
    };
    let s = skip.len();
    Some(Diagnostic::Note(format!(
        "local changes from {source}: {s} path{} on the skip list, {n} file{} ({} bytes) \
         searched here; served commit {}; record {record}",
        crate::verbose::plural(s),
        crate::verbose::plural(n),
        bytes,
        short(commit)
    )))
}

/// The baseline plus what watchman says `changed`, and the record's `inputs`
/// as they are now, when the variables and the inputs it keeps are
/// as they were, but for HEAD, the ref it is on, the packed refs and the
/// index; else why git must be asked again.
///
/// Why those four may move with no ask. The skip list must hold every path
/// where the work tree W differs from the served commit C, and each path
/// that the client's excludes hide of C. C never changes. W changes only
/// by writes to files, and watchman reports each. So if the baseline B0
/// held the paths where W0 differed from C when git was asked, then
/// `W1 != C` is inside `B0 + (W1 != W0)`, which is inside `B0 + what watchman
/// says`. The paths of C that the excludes hide are in B0 too: through
/// `excluded` when tracked, through status or diff-tree when not; they
/// depend on C and the exclude files, which stay stamped. HEAD, a ref or
/// the packed refs moving (a commit, `reset --soft`, a checkout, a
/// rebase) changes none of this: a checkout or rebase writes the files it
/// changes, and watchman says so. Staging (`add`, `add -f`, `rm --cached`)
/// writes no file. So B0 stays a superset, and only grows.
///
/// What the index still decides is whether a new ask would refuse: a
/// hidden entry (skip-worktree, assume-unchanged), a submodule, and a file
/// that a conversion applies to and that is tracked now. [`tracked`] reads
/// the entries again (one git run) when the index moved: the same digest
/// as in the record means the same answer; another is checked by
/// [`converts`]; a hidden entry or a submodule asks git, which refuses. With
/// `GIT_ATTR_SOURCE` set attributes follow HEAD, so a move of it asks too.
///
/// What HEAD still decides is git's settings: `includeIf "onbranch:..."`
/// reads a config file on one branch and not on another, with no file
/// changed, and that file may turn a conversion on or name another
/// excludes or attributes file, which no stamp covers. So when HEAD itself
/// moved (a checkout, a rebase; a commit moves the ref only), git lists
/// its settings again (one git run) and they must be those of the record,
/// else git is asked. A reftable repository never rewrites HEAD, so there
/// a move of a list of ref tables counts as one of HEAD, a commit too.
fn since(
    top: &Path,
    token: &crate::source::Token,
    mut skip: Vec<String>,
    mut rec: Inputs,
    changed: Vec<String>,
    commit: &str,
) -> Result<(Vec<String>, Inputs), String> {
    let (git, index, moves) = (rec.git.clone(), rec.index.clone(), rec.moves.clone());
    let was = rec.stamps.clone();
    if let Some((name, _)) = env().iter().find(|v| !rec.env.contains(v)) {
        return Err(format!("{name} changed"));
    }
    let now = stamps(&inputs(top, &git));
    let moved: Vec<&String> = (now.iter().filter(|s| !was.contains(s)))
        .chain(was.iter().filter(|s| !now.contains(s)))
        .map(|(path, _)| path)
        .collect();
    if let Some(path) = moved.iter().find(|p| **p != &index && !moves.contains(p)) {
        return Err(format!("{path} changed"));
    }
    let mut listed = None;
    if let Some(path) = moved.iter().find(|p| moves.contains(p))
        && std::env::var_os("GIT_ATTR_SOURCE").is_some()
    {
        return Err(format!("{path} changed"));
    }
    if moved.contains(&&index) {
        let asked = || format!("{index} changed");
        let (digest, attrs_as_tracked, has_attrs) = tracked_info(top).map_err(|_| asked())?;
        if digest != rec.entries {
            let held = listed.insert(settings(top));
            let held = Some(&held[..]).filter(|l| !l.is_empty());
            converts(top, held, &skip, attrs_as_tracked, has_attrs, commit).map_err(|_| asked())?;
            rec.entries = digest;
        }
    }
    if (moved.iter()).any(|p| moves.first() == Some(*p) || p.ends_with(TABLES)) {
        let listed = listed.unwrap_or_else(|| settings(top));
        if listed.is_empty() || rec.settings != digest(&listed) {
            return Err("git's settings changed with the branch".to_owned());
        }
    }
    if !moved.is_empty() {
        rec.stamps = now;
    }
    let mut ignore_changed = false;
    for p in changed {
        if p == ".git" || p.starts_with(".git/") {
            continue;
        }
        if p.rsplit('/').next() == Some(".gitattributes") {
            return Err(format!("{p} changed"));
        }
        // ripgrep stops the outer ignore rules at a nested repository, where
        // the watchman terms do not: its whole tree is searched.
        if let Some(dir) = p.strip_suffix("/.git") {
            skip.push(format!("{dir}/"));
        }
        if let Some(dir) = crate::walk::ignore_file_dir(&p) {
            skip.push(format!("{dir}/"));
            ignore_changed |= !p.contains("/.git/");
        }
        // Gone, or below a symlink now: it may have been a directory of
        // tracked files.
        if crate::checkout::lstat(top, &p).is_none() {
            skip.push(format!("{p}/"));
        }
        skip.push(p);
    }
    if ignore_changed {
        let exclude = git.get(INFO_EXCLUDE).map(String::as_str);
        rec.prune = collect_prune(top, token, exclude, &skip);
    }
    skip.sort_unstable();
    skip.dedup();
    if skip.len() > MAX_SKIP {
        return Err(format!("more than {MAX_SKIP} paths changed"));
    }
    Ok((skip, rec))
}

/// Where `info/exclude` lies among [`git_inputs`]'s paths (`Inputs::git`).
const INFO_EXCLUDE: usize = 5;

/// The ignore rules of the checkout as watchman terms, or none. None as well
/// when an ignore file that ripgrep reads is neither tracked nor on `skip`, in
/// a directory that holds a tracked file, holds a `!` rule: git status never
/// lists a git-ignored one (a personal `.ignore`), so a rule of it that hides
/// tracked files has no skip entry for them, and a term would keep their edits
/// and deletions out of the answer. Without a `!` rule, the terms leave out the
/// rules of such files and keep the rest.
fn collect_prune(
    top: &Path,
    token: &crate::source::Token,
    exclude: Option<&str>,
    skip: &[String],
) -> Option<Vec<String>> {
    let global = crate::checkout::global_excludes();
    let names = crate::source::ignore_files(top, token)?;
    let covered = |name: &String| {
        skip.iter()
            .any(|s| s == "/" || s == name || (s.ends_with('/') && name.starts_with(s.as_str())))
    };
    // Each such file, by its directory: only a directory that holds a
    // tracked file has one that git status would not list.
    let mut loose: std::collections::HashMap<&[u8], &[u8]> = names
        .iter()
        .filter(|n| !covered(n))
        .map(|n| {
            (
                n.as_bytes(),
                n.rsplit_once('/').map_or("", |(d, _)| d).as_bytes(),
            )
        })
        .collect();
    if !loose.is_empty() {
        let dirs: std::collections::HashSet<&[u8]> = loose.values().copied().collect();
        let mut held = std::collections::HashSet::new();
        vcs::Repo::discover(top)?
            .tracked(|entry| {
                loose.remove(entry.path);
                let mut p = entry.path;
                while let Some(i) = p.iter().rposition(|&b| b == b'/') {
                    p = &p[..i];
                    if let Some(&d) = dirs.get(p) {
                        held.insert(d);
                    }
                }
                if let Some(&d) = dirs.get(&b""[..]) {
                    held.insert(d);
                }
                Ok(())
            })
            .ok()?;
        // Those that hide tracked files have no skip entry for them: their own
        // rules make no term, so edits under them are still seen. A `!` rule
        // of one may bring back what another prunes: no terms then.
        let unlisted: Vec<&String> = names
            .iter()
            .filter(|n| loose.get(n.as_bytes()).is_some_and(|d| held.contains(d)))
            .collect();
        if !unlisted.is_empty() {
            for name in &unlisted {
                let (rules, err) = ignore::gitignore::Gitignore::new(top.join(name));
                if err.is_some() || rules.num_whitelists() > 0 {
                    return None;
                }
            }
            let kept: Vec<String> = names
                .iter()
                .filter(|n| !unlisted.contains(n))
                .cloned()
                .collect();
            return crate::walk::prune_terms(top, &kept, exclude, global.as_deref());
        }
    }
    crate::walk::prune_terms(top, &names, exclude, global.as_deref())
}

/// The list of ref tables of a reftable repository, in a git directory.
const TABLES: &str = "reftable/tables.list";

/// What [`git_inputs`] finds: the paths; the path of `info/exclude`; the
/// path of the index; and those of HEAD, the packed refs, the ref HEAD is
/// on and the ref tables, which may move without a new ask (see [`since`]).
type GitInputs = (Vec<String>, String, String, Vec<String>);

/// The files in the git directory of the checkout at `top` that decide
/// what git status says: HEAD, the ref it is on, the packed refs, the
/// index, the repository's config and the worktree's, and its
/// `info/exclude` and `info/attributes`; and the config files that git
/// reads, from its settings `listed`; as paths. And the rest of [`Inputs`].
fn git_inputs(top: &Path, listed: &[u8]) -> Result<GitInputs, String> {
    let names = [
        "HEAD",
        "index",
        "config",
        "config.worktree",
        "packed-refs",
        "info/exclude",
        "info/attributes",
    ];
    let repo = vcs::Repo::discover(top).ok_or_else(|| vcs::no_repo(top))?;
    let show = |p: PathBuf| p.display().to_string();
    let mut lines: Vec<String> = names.iter().map(|n| show(repo.path(n))).collect();
    // The ref HEAD is on, when it is on one. A layout that cannot be read
    // (reftable) has none: its tables are watched below. A HEAD that only
    // git reads is asked of git.
    let branch = match repo.head() {
        Ok(head) => head.name,
        Err(_) if !repo.is_reftable() => repo.branch_from_git(),
        Err(_) => None,
    };
    if let Some(name) = branch.filter(|n| n.starts_with("refs/")) {
        lines.push(show(repo.path(&name)));
    }
    let exclude = lines[INFO_EXCLUDE].clone();
    let index = lines[1].clone();
    let mut moves = vec![lines[0].clone(), lines[4].clone()];
    moves.extend(lines.get(names.len()).cloned());
    // A reftable repository never rewrites HEAD: a checkout writes the
    // list of tables beside it (a linked worktree has its own), and a
    // commit the list of the common git directory.
    let beside = Path::new(&lines[0]).with_file_name(TABLES);
    let shared = repo.common_dir().join(TABLES);
    for list in [beside, shared] {
        let list = list.display().to_string();
        if !moves.contains(&list) && Path::new(&list).exists() {
            lines.push(list.clone());
            moves.push(list);
        }
    }
    lines.extend(config_files(top, listed));
    Ok((lines, exclude, index, moves))
}

/// The config files that git reads in the checkout at `top`: the system,
/// global and repository files, those that `include.path` and `includeIf`
/// name, the system config and attributes files that git would read (also
/// when missing or empty, so that they hold no setting yet), and the
/// excludes and attributes files that one of them sets; as paths. `listed` is what [`settings`] printed.
fn config_files(top: &Path, listed: &[u8]) -> Vec<String> {
    // `file:<path>`, then `<key>\n<value>`, for each setting.
    let mut records = vcs::records(listed);
    let mut paths = Vec::new();
    while let (Some(origin), Some(setting)) = (records.next(), records.next()) {
        let Some(origin) = std::str::from_utf8(origin)
            .ok()
            .and_then(|o| o.strip_prefix("file:"))
        else {
            continue;
        };
        let origin = top.join(origin);
        paths.extend(included(&origin, setting).map(|p| p.display().to_string()));
        paths.push(origin.display().to_string());
    }
    // None with `GIT_CONFIG_NOSYSTEM` or `GIT_ATTR_NOSYSTEM`.
    let system = |path: Option<PathBuf>| {
        path.map(|p| p.display().to_string())
            .ok_or_else(String::new)
    };
    let mut found = vec![
        system(vcs::system_config()),
        system(vcs::system_attributes()),
    ];
    // The setting that wins, as `git config --path` prints it; git has to
    // say when the list is empty (it failed) or a value is not plain.
    for key in ["core.excludesFile", "core.attributesFile"] {
        let derived = Some(listed)
            .filter(|l| !l.is_empty())
            .and_then(|l| vcs::path_of(&vcs::values(l, &key.to_ascii_lowercase())));
        found.push(match derived {
            Some(path) => path.ok_or_else(String::new),
            None => vcs::git(top, &["config", "--path", key]).and_then(vcs::line),
        });
    }
    for found in found {
        paths.extend(found.map(|p| top.join(p).display().to_string()));
    }
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Every setting that git reads in the checkout at `top`, and the file
/// it comes from, as `git config --list --show-origin -z` prints them.
fn settings(top: &Path) -> Vec<u8> {
    vcs::listed(top).unwrap_or_default()
}

/// The file that `setting` (`<key>\n<value>`) of the config file `origin`
/// includes, when it is `include.path` or `includeIf.<condition>.path`,
/// whether the condition holds or not: a `~/` path is in `HOME`, a
/// relative one beside `origin`.
fn included(origin: &Path, setting: &[u8]) -> Option<PathBuf> {
    let (key, value) = std::str::from_utf8(setting).ok()?.split_once('\n')?;
    let include = key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path");
    if !include {
        return None;
    }
    match value.strip_prefix("~/") {
        Some(rest) => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
        None => Some(origin.parent()?.join(value)),
    }
}

/// The digest of git's settings `listed`, as [`settings`] prints them.
fn digest(listed: &[u8]) -> String {
    let hash = crate::source::fnv_with(crate::source::FNV_BASIS, listed);
    format!("{hash:016x}")
}

/// The variables that choose which config and attributes files git reads,
/// with their values. Git never sees those that point it at another
/// repository or add settings (`GIT_DIR`, `GIT_CONFIG_COUNT`,
/// `GIT_CONFIG_PARAMETERS`): [`vcs::git`] removes them.
const VARS: [&str; 7] = [
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_GLOBAL",
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_ATTR_NOSYSTEM",
    "GIT_ATTR_SOURCE",
];

/// Each of [`VARS`] and its value now, when it is set.
fn env() -> Vec<(String, Option<String>)> {
    VARS.iter()
        .map(|&name| {
            let value = std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
            (name.to_owned(), value)
        })
        .collect()
}

/// Every input: those of the git directory, the global git config, ignore
/// and attributes files, and the ignore files above the checkout.
fn inputs(top: &Path, git: &[String]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = git.iter().map(PathBuf::from).collect();
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let home = var("HOME");
    paths.extend(var("GIT_CONFIG_GLOBAL").or_else(|| home.as_ref().map(|h| h.join(".gitconfig"))));
    let xdg = var("XDG_CONFIG_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    if let Some(xdg) = xdg {
        paths.extend(["git/config", "git/ignore", "git/attributes"].map(|f| xdg.join(f)));
    }
    paths.extend(crate::checkout::global_excludes());
    // Not their `.gitignore`: git and rg stop at the top of a repository.
    for dir in top.ancestors().skip(1) {
        paths.extend([".ignore", ".rgignore"].map(|f| dir.join(f)));
    }
    paths
}

/// Each of `paths`, with its size and mtime when it exists.
fn stamps(paths: &[PathBuf]) -> Vec<(String, Option<(u64, i64)>)> {
    paths
        .iter()
        .map(|p| {
            let stamp = crate::walk::stamp(p).map(|s| (s.len, s.mtime_ns));
            (p.display().to_string(), stamp)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use std::time::{Duration, Instant};

    use super::{Lock, git_inputs};
    use crate::vcs::{git, line, listed};

    /// A waiter gets the lock when the holder lets go, before its wait is
    /// over, and says it waited; one whose wait is over asks without it, and
    /// the thread that was blocked for it lets go once it has the lock.
    #[test]
    fn a_waiter_takes_the_lock_when_the_holder_lets_go_or_gives_up() {
        let tmp = tempfile::tempdir().unwrap();
        let record = tmp.path().join("sub/r.bin");
        let mut out = Vec::new();
        let wait = Duration::from_secs(30);
        let first = Lock::take_within(wait, Some(&record), &mut out);
        assert!(!first.waited && first._file.is_some());
        let lock = tmp.path().join("sub/r.bin.lock");
        // Opening it again must not truncate it, as `File::create` would.
        std::fs::write(&lock, b"kept").unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(first);
        });
        let started = Instant::now();
        let second = Lock::take_within(wait, Some(&record), &mut out);
        assert!(second.waited && second._file.is_some());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "not the whole wait"
        );
        holder.join().unwrap();
        assert_eq!(std::fs::read(&lock).unwrap(), b"kept", "not truncated");

        let third = Lock::take_within(Duration::from_millis(100), Some(&record), &mut out);
        assert!(third.waited && third._file.is_none(), "gave up");
        drop(second);
        // The thread that waited for the third gets the lock and drops it.
        let file = std::fs::File::open(&lock).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while file.try_lock().is_err() {
            assert!(Instant::now() < until, "the lock stays held");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(Lock::take_within(wait, None, &mut out)._file.is_none());
    }

    /// A commit in the repository at `top`.
    fn commit(top: &Path) {
        let ident = ["-c", "user.name=a", "-c", "user.email=a@b"];
        let args = [&ident[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat();
        git(top, &args).unwrap();
    }

    /// A HEAD file that git reads and gix-ref refuses (a space after the ref
    /// name) is on a branch whose ref is watched, as for any other HEAD.
    #[test]
    fn the_ref_of_a_head_that_only_git_reads_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(tmp.path()).unwrap();
        git(&top, &["init", "-q", "-b", "main"]).unwrap();
        commit(&top);
        let (before, ..) = git_inputs(&top, &listed(&top).unwrap()).unwrap();
        std::fs::write(top.join(".git/HEAD"), "ref: refs/heads/main \n").unwrap();
        git(&top, &["status", "--porcelain"]).expect("git reads this HEAD");
        let (lines, ..) = git_inputs(&top, &listed(&top).unwrap()).unwrap();
        let ref_path = top.join(".git/refs/heads/main").display().to_string();
        assert!(before.contains(&ref_path), "{before:?}");
        assert!(lines.contains(&ref_path), "{lines:?}");
    }

    /// The path of the ref HEAD is on and the one of `info/exclude` are
    /// those that `git rev-parse --git-path` gives, in the main work tree,
    /// a linked one, one with its git directory elsewhere, and for refs
    /// that each work tree has of its own.
    #[test]
    fn the_ref_and_exclude_paths_are_what_git_says() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (main, linked, apart) = (root.join("main"), root.join("linked"), root.join("apart"));
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q"]).unwrap();
        commit(&main);
        git(
            &main,
            &["worktree", "add", "-q", "-b", "other", "../linked"],
        )
        .unwrap();
        std::fs::create_dir(&apart).unwrap();
        git(
            &apart,
            &["init", "-q", "--separate-git-dir", "../apart.git"],
        )
        .unwrap();
        commit(&apart);
        for (top, head) in [
            (&main, None),
            (&linked, None),
            (&apart, None),
            (&main, Some("refs/worktree/w")),
            (&main, Some("refs/bisect/b")),
        ] {
            if let Some(head) = head {
                git(top, &["update-ref", head, "HEAD"]).unwrap();
                git(top, &["symbolic-ref", "HEAD", head]).unwrap();
            }
            let (lines, exclude, ..) = git_inputs(top, &listed(top).unwrap()).unwrap();
            let said = |args: &[&str]| line(git(top, args).unwrap()).unwrap();
            let name = said(&["rev-parse", "--symbolic-full-name", "HEAD"]);
            let path = said(&["rev-parse", "--git-path", &name]);
            assert_eq!(
                lines[7],
                top.join(path).display().to_string(),
                "{top:?} {name}"
            );
            let path = said(&["rev-parse", "--git-path", "info/exclude"]);
            let path = top.join(path).display().to_string();
            assert_eq!(exclude, path, "{top:?}");
        }
    }
}
