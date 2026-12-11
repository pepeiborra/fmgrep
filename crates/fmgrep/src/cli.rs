use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::Parser;

mod args;
mod frames;
mod locate;
pub(crate) mod params;
mod print;
mod serve;
mod status;
mod trust;

use crate::diagnostic::Diagnostic;
use crate::events::JsonSink;
use crate::fetch::Ask;
use crate::filter::SearchPath;
use crate::index::{INDEX_DIR, IndexRequest, run_index};
use crate::manifest::{BLOBS_SHARD, MANIFEST_FORMAT, Manifest, read_manifest};
use crate::output::{MatchWriter, WRITE_FAILED};
use crate::query::{Loaded, answer_started, load};
use crate::remote::{Conn, Server, Source};
use crate::sharded::DocfmIndex;
use crate::sink::{Discard, MatchSink};
use crate::wire::{IndexSummary, OutputReport, ServeStatus};
use crate::{baseline, checkout, merge};
use args::{Cli, Command, Search, ServeArgs, StatusArgs};
use locate::{Located, Near, locate, near};
use params::{Mode, QueryParams};
use serve::{ServeRequest, run_serve};

/// What a successful dispatch produced.
pub enum Outcome {
    Index(#[cfg_attr(not(test), allow(dead_code))] IndexSummary),
    Query(OutputReport),
    /// `serve` ended, help or the version printed, `status` printed, or
    /// `--shutdown` answered.
    Done,
}

fn serve(a: &ServeArgs, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<Outcome, String> {
    let found = locate(a.path.as_deref().unwrap_or(Path::new(".")))?;
    let manifest = open_index(&found)?;
    let req = ServeRequest {
        index_dir: &found.index_dir,
        manifest: &manifest,
        corpus_root: root_of(&found, &manifest),
        listen: (!a.stdio).then_some(a.listen),
        watch: !a.no_watch,
        log: a.log_queries,
    };
    run_serve(&req, input, out)?;
    Ok(Outcome::Done)
}

/// `status`: what a search started in PATH (else the cwd) uses, the index
/// or server that [`choose`] and [`reach`] pick, with `--server` as a
/// search's, and of an index what its check of what changed just did.
/// Fails where that search fails before it searches, in its words.
fn status(a: &StatusArgs, env: Env, out: &mut dyn Write) -> Result<Outcome, String> {
    let start = a.path.as_deref().unwrap_or(Path::new("."));
    let here = match &a.path {
        Some(path) => format!("in {}", path.display()),
        None => "here".to_owned(),
    };
    // A local index is the only one whose data this process can read.
    let choice = choose(None, a.server.as_deref(), env, start).map_err(String::from)?;
    if let (true, Choice::Server(server, _)) = (a.verify, &choice) {
        return Err(format!(
            "a search {here} uses the server {server}; --verify checks a local index"
        ));
    }
    let (found, note) = match choice {
        Choice::Index { found, note } => (found, note),
        Choice::Server(server, note) => match reach(&server, Some(start))? {
            Reached::Conn(mut conn) => {
                let reply = serve::status_on(&mut conn)?;
                let note = note.unwrap_or_default();
                let first = format!("a search {here} uses {server}{note}");
                serve::report(out, a.json, &first, &reply)?;
                return Ok(Outcome::Done);
            }
            Reached::Index { found, note } => (found, Some(note)),
        },
    };
    let manifest = open_index(&found)?;
    let facts = status::check(
        &found.index_dir,
        &manifest,
        root_of(&found, &manifest),
        a.verify,
    )?;
    let dir = std::fs::canonicalize(&found.index_dir).unwrap_or(found.index_dir);
    let note = note.unwrap_or_default();
    let first = format!(
        "a search {here} uses the local index {}{note}",
        dir.display()
    );
    let json = a.json.then(|| status::Json {
        manifest: &manifest,
        uses: &dir,
        note: Some(note.as_str()).filter(|n| !n.is_empty()),
        facts: &facts,
    });
    print::status(out, json, &first, &manifest)?;
    if !a.json {
        status::print(out, &facts)?;
    }
    Ok(Outcome::Done)
}

/// The manifest of the index already located at `found`. A files-source
/// dotdir reads the tree it sits in, not the manifest's.
fn open_index(found: &Located) -> Result<Manifest, String> {
    if !found.index_dir.join(BLOBS_SHARD).is_file() {
        return Err(format!(
            "error: {} has no {BLOBS_SHARD}",
            found.index_dir.display()
        ));
    }
    tracing::info_span!("manifest").in_scope(|| read_manifest(&found.index_dir))
}

/// `typed`, resolved from the cwd, as `p`'s PATHs into the indexed `tree`.
/// `client` is set when a server holds the index.
fn rebase(
    p: &mut QueryParams,
    typed: &[String],
    tree: Option<&Path>,
    commit: Option<&str>,
    client: bool,
) -> Result<(), String> {
    match (tree, typed.first()) {
        (Some(tree), _) => rebase_into(p, typed, tree, "indexed tree"),
        // A server takes any checkout of its tree, so it asks for no commit.
        (None, Some(t)) if client && commit.is_some() => Err(format!(
            "error: {t} is in no git checkout; search from a checkout of the served tree, \
             or filter its paths with -g GLOB"
        )),
        (None, Some(t)) => Err(match commit {
            Some(id) => format!(
                "error: {t} is in no git checkout that has commit {}, the one this index holds; \
                 search from such a checkout, or filter its paths with -g GLOB",
                checkout::short(id)
            ),
            None => format!(
                "error: this index holds copies of the files and records neither their tree nor \
                 a commit, so {t} cannot be placed in it; filter its paths with -g GLOB instead"
            ),
        }),
        (None, None) => Ok(()),
    }
}

/// [`rebase`] into `tree`, which errors call `what`. A PATH that is a
/// symlink to something in `tree` is searched as its target and keeps the
/// name typed.
fn rebase_into(
    p: &mut QueryParams,
    typed: &[String],
    tree: &Path,
    what: &str,
) -> Result<(), String> {
    if typed.is_empty() {
        return Ok(());
    }
    let root = resolve(tree)?;
    p.paths = typed
        .iter()
        .map(|t| {
            let mut abs = resolved(t)?;
            if let Some(to) = target(&abs).filter(|to| to.starts_with(&root)) {
                abs = to;
            }
            let outside = || format!("error: {t} is outside the {what} at {}", root.display());
            let rel = abs.strip_prefix(&root).map_err(|_| outside())?;
            let parts: Option<Vec<&str>> =
                rel.components().map(|c| c.as_os_str().to_str()).collect();
            Ok(SearchPath {
                path: parts
                    .map(|p| p.join("/"))
                    .ok_or_else(|| format!("error: {t} is not UTF-8"))?,
                name: t.clone(),
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(())
}

fn resolve(p: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(p).map_err(|e| format!("error: cannot resolve {}: {e}", p.display()))
}

/// The typed PATH `t` as an absolute path. A symlink names its own path;
/// [`target`] gives where it leads.
fn resolved(t: &str) -> Result<PathBuf, String> {
    let path = Path::new(t);
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => Ok(resolve(dir)?.join(name)),
        (_, Some(name)) => Ok(resolve(Path::new("."))?.join(name)),
        _ => resolve(path),
    }
}

/// Where the symlink `abs` leads, fully resolved; none when `abs` is no
/// symlink or its target is missing.
fn target(abs: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(abs).ok()?;
    meta.is_symlink().then(|| std::fs::canonicalize(abs).ok())?
}

/// The checkout that holds the path `abs`, if any.
fn checkout_at(abs: &Path) -> Option<PathBuf> {
    let dir = match abs.is_dir() {
        true => abs,
        false => abs.parent()?,
    };
    checkout::top(dir)
}

/// The checkout that holds the typed PATH `t`, if any. A symlink goes
/// with its target's checkout, else with its own.
fn checkout_of(t: &str) -> Option<PathBuf> {
    let abs = resolved(t).ok()?;
    if let Some(to) = target(&abs)
        && let Some(top) = checkout_at(&to)
    {
        return Some(top);
    }
    checkout_at(&abs)
}

/// The checkout that holds every typed PATH: none when there are no
/// PATHs, when they lie in different checkouts, or in none.
fn paths_checkout(typed: &[String]) -> Option<PathBuf> {
    let mut tops = typed.iter().map(|t| checkout_of(t));
    let first = tops.next()??;
    tops.all(|t| t.as_ref() == Some(&first)).then_some(first)
}

/// The tree a load of `found` reads the files from, when it overrides the
/// manifest's: none for stored documents.
fn root_of<'a>(found: &'a Located, manifest: &Manifest) -> Option<&'a Path> {
    found.root.as_deref().filter(|_| !manifest.store_docs)
}

/// The tree a manifest's paths are relative to. Stored documents outside
/// their tree are the files of their commit, so the tree is the top of
/// the checkout that holds the PATHs or else the cwd's, the first that has
/// that commit.
fn tree_of(found: &Located, manifest: &Manifest, typed: &[String]) -> Option<PathBuf> {
    let known = found
        .root
        .clone()
        .or_else(|| manifest.corpus_root.as_ref().map(PathBuf::from));
    if known.is_some() || !manifest.store_docs {
        return known;
    }
    let id = git_commit_of(manifest)?;
    let cwd = std::fs::canonicalize(".").ok()?;
    let has = |top: &PathBuf| {
        crate::source::recorded(top, &crate::source::Of::commit(id))
            || crate::vcs::has_commit(top, id).unwrap_or(false)
    };
    [paths_checkout(typed), checkout::top(&cwd)]
        .into_iter()
        .flatten()
        .find(has)
}

/// The id of the git commit that `manifest` records, by its full id.
fn git_commit_of(manifest: &Manifest) -> Option<&str> {
    let c = manifest.commit.as_ref()?;
    checkout::git_commit(&c.vcs, &c.id).then_some(c.id.as_str())
}

/// What a search started in `start` reads, before it reads anything.
enum Choice {
    /// The index found, and what a search warns of the server it passed
    /// over, if any.
    Index {
        found: Located,
        note: Option<String>,
    },
    /// The server, and what a search warns of the server it passed over,
    /// if any.
    Server(Server, Option<String>),
}

/// Why [`choose`] picks nothing.
enum Unchosen {
    /// A witness that cannot be used: never a silent fallback.
    Bad(String),
    /// No index and no server.
    Missing(String),
}

impl From<Unchosen> for String {
    fn from(u: Unchosen) -> String {
        match u {
            Unchosen::Bad(e) | Unchosen::Missing(e) => e,
        }
    }
}

/// `--server`; else `--index`; else the index or witness file found by
/// walking up from `start`, which wins over the server that `env`
/// (`FMGREP_SERVER`) gives; else that server. `env` is called only when neither flag is
/// given, and a value that is not UTF-8 fails only a choice that needs it.
fn choose(
    index: Option<&Path>,
    server: Option<&str>,
    env: Env,
    start: &Path,
) -> Result<Choice, Unchosen> {
    if let Some(addr) = server {
        let addr = addr.to_owned();
        let from = Source::Flag;
        return Ok(Choice::Server(Server { addr, from }, None));
    }
    if let Some(index) = index {
        let found = locate(index).map_err(Unchosen::Missing)?;
        return Ok(Choice::Index { found, note: None });
    }
    let from_env = |addr| Server {
        addr,
        from: Source::Env,
    };
    Ok(match (near(start).map_err(Unchosen::Bad)?, env()) {
        (Near::Index(found), Ok(Some(addr))) => {
            let note = format!(", not {}", from_env(addr));
            Choice::Index {
                found,
                note: Some(note),
            }
        }
        (Near::Index(found), _) => Choice::Index { found, note: None },
        (Near::Witness(w), env) => {
            // A repository picks the host: only a trusted one is contacted.
            trust::check(&w).map_err(Unchosen::Bad)?;
            let note = match env {
                Ok(Some(addr)) if addr != w.addr => Some(format!(", not {}", from_env(addr))),
                _ => None,
            };
            let from = Source::Witness(w.file);
            Choice::Server(Server { addr: w.addr, from }, note)
        }
        (Near::Missing(_), Ok(Some(addr))) => Choice::Server(from_env(addr), None),
        (Near::Missing(e), Ok(None)) | (Near::Missing(_), Err(e)) => {
            return Err(Unchosen::Missing(e));
        }
    })
}

/// A connection to a server, or the index a search falls back to.
enum Reached {
    Conn(Conn),
    Index { found: Located, note: String },
}

/// Connect to `server`. When `--server` gave it and it cannot be reached,
/// an index found by walking up from `start`, if given, answers instead;
/// with `FMGREP_SERVER` or a witness file, the nearest `.fmgrep` has
/// already won.
fn reach(server: &Server, start: Option<&Path>) -> Result<Reached, String> {
    let e = match Conn::connect(&server.addr) {
        Ok(conn) => return Ok(Reached::Conn(conn)),
        Err(e) => e,
    };
    if matches!(server.from, Source::Flag)
        && let Some(Ok(found)) = start.map(locate)
    {
        let note = format!(": cannot reach {server} ({e})");
        return Ok(Reached::Index { found, note });
    }
    Err(format!("error: cannot reach {server}: {e}"))
}

/// A search: what [`choose`] and [`reach`] pick from the cwd. A PATTERN that
/// is not a regex says how to search for it as it is. As in rg, a PATH that
/// does not exist is an error that leaves the others searched, and the
/// search exits 2 whatever it found.
fn search(
    s: &Search,
    env: Env,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
    printing: bool,
    retain: Option<&mut Option<LocalState>>,
) -> Result<Outcome, String> {
    let patterns = !s.fixed_strings && s.expr.is_none() && s.expr_json.is_none();
    let (typed, mut errors) = existing_paths(&s.paths());
    let found = find(
        s,
        env,
        input,
        out,
        tty,
        printing,
        &typed,
        !errors.is_empty(),
        retain,
    );
    // A PATH that exists, with no file the index or the added files hold:
    // rg would search it, an index cannot.
    if let Ok(Outcome::Query(r)) = &found {
        errors.extend(r.unindexed.iter().filter_map(|t| unindexed_error(t)));
    }
    // A pattern /x/ matches its slashes too, as in rg; v0.1.0 read it as x.
    // Each such pattern that found nothing says so, in a search of several.
    if patterns && let Ok(Outcome::Query(r)) = &found {
        for t in (s.typed_terms().iter())
            .filter(|t| t.len() > 1 && t.starts_with('/') && t.ends_with('/'))
            .filter(|t| found_nothing(r, t))
        {
            fmgrep_index::eprintln_whole!(
                "note: the pattern {t} matches its slashes too; write {} for what they hold",
                &t[1..t.len() - 1]
            );
        }
    }
    let found = found.map_err(|e| match e {
        // A NUL is no matter of syntax: -F would not help.
        e if patterns
            && e.contains("invalid regex pattern")
            && !e.contains("impossible to match") =>
        {
            format!("{e}\nhint: to search for the text as it is, pass -F")
        }
        e => e,
    });
    match found {
        Ok(done) if errors.is_empty() => Ok(done),
        Ok(_) => Err(errors.join("\n")),
        Err(e) => {
            errors.extend(Some(e).filter(|e| !e.is_empty()));
            Err(errors.join("\n"))
        }
    }
}

/// The error for the PATH `t`, which exists and holds no file the index or the
/// added files hold; none for a directory in which rg would read nothing
/// either (empty, or holding only hidden, ignored or binary files), where the
/// search simply found nothing.
fn unindexed_error(t: &str) -> Option<String> {
    let path = std::path::Path::new(t);
    if path.is_dir() {
        match crate::walk::rg_reads_in(path) {
            Ok(true) => {}
            Ok(false) => return None,
            // rg's words: the directory it cannot list, and why.
            Err((dir, why)) => {
                let dir = if dir.as_os_str().is_empty() {
                    path
                } else {
                    &dir
                };
                return Some(format!("error: {}: {why}", dir.display()));
            }
        }
    }
    Some(match respelled(t) {
        Some(real) => format!(
            "error: {t}: spelled in another case than on disk ({real}); the index holds names as \
             they are"
        ),
        None => format!(
            "error: {t}: not in the index (hidden, ignored, binary, a symlink, or new to a \
             --store-docs index); search it with rg"
        ),
    })
}

/// Where the PATH `t` is on disk, when `t` differs from it only in case, as on
/// a case-insensitive file system: its last components, as spelled there.
fn respelled(t: &str) -> Option<String> {
    use std::path::Component::Normal;
    let typed = std::path::Path::new(t);
    // A symlink is another name, not another case.
    if std::fs::symlink_metadata(typed).ok()?.is_symlink() {
        return None;
    }
    let real = std::fs::canonicalize(typed).ok()?;
    let mut spelled = Vec::new();
    let mut other = false;
    for (a, b) in typed.components().rev().zip(real.components().rev()) {
        let (Normal(a), Normal(b)) = (a, b) else {
            break;
        };
        if !a.eq_ignore_ascii_case(b) {
            return None;
        }
        other |= a != b;
        spelled.push(b.to_string_lossy());
    }
    spelled.reverse();
    other.then(|| spelled.join("/"))
}

/// The PATHs `told` that exist, and the errors, one for each that does
/// not: rg's words, with `error:` before them.
fn existing_paths(told: &[String]) -> (Vec<String>, Vec<String>) {
    let mut existing = Vec::new();
    let mut errors = Vec::new();
    for t in told {
        match std::fs::metadata(t) {
            Ok(_) => existing.push(t.clone()),
            Err(e) => errors.push(format!("error: {t}: {e}")),
        }
    }
    (existing, errors)
}

/// Whether the pattern `t` found nothing: its own section if it has one,
/// else its own total in a counting search of an expression, else the whole
/// search.
fn found_nothing(r: &OutputReport, t: &str) -> bool {
    if let Some(q) = r.queries.iter().find(|q| q.term == t) {
        return q.total_matches == 0 && q.docs_matched == 0;
    }
    if let Some(leaf) = (r.queries.iter())
        .flat_map(|q| &q.leaves)
        .find(|l| l.term == crate::expr::Expr::Regex(t.to_owned()).to_string())
    {
        return leaf.total_matches == 0;
    }
    (r.queries.iter()).all(|q| q.total_matches == 0 && q.docs_matched == 0)
}

/// [`search`] without the hint, of the PATHs `typed` that exist; `missing`
/// when some PATH does not.
#[allow(clippy::too_many_arguments)]
fn find(
    s: &Search,
    env: Env,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
    printing: bool,
    typed: &[String],
    missing: bool,
    retain: Option<&mut Option<LocalState>>,
) -> Result<Outcome, String> {
    if s.shutdown {
        let addr = s
            .server
            .as_deref()
            .ok_or("error: --shutdown needs --server ADDR; FMGREP_SERVER does not stop a server")?;
        return serve::shutdown(addr);
    }
    let mut p = s.params(input, printing, tty)?;
    // Every PATH is missing: no search is left to run, and the caller says why.
    if typed.is_empty() && missing {
        return Err(String::new());
    }
    p.cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ignore = s.ignore_local_changes;
    let cwd = Path::new(".");
    let choice = match choose(s.index.as_deref(), s.server.as_deref(), env, cwd) {
        Ok(choice) => choice,
        Err(Unchosen::Bad(e)) => return Err(e),
        Err(Unchosen::Missing(e)) if s.index.is_none() && env().is_err() => return Err(e),
        Err(_) if ignore => return Err(NEEDS_SERVER.to_owned()),
        Err(Unchosen::Missing(e)) => return Err(e),
    };
    // With `ignore`, a server that cannot be reached is an error.
    let fallback = (!ignore).then_some(cwd);
    let (found, note) = match choice {
        Choice::Index { found, note } => (found, note),
        Choice::Server(server, note) => match reach(&server, fallback)? {
            Reached::Conn(conn) => {
                if let Some(note) = note {
                    fmgrep_index::eprintln_whole!("warning: Using {server}{note}");
                }
                return client(&server, conn, ignore, p, typed, s.json, out);
            }
            Reached::Index { found, note } => (found, Some(note)),
        },
    };
    if ignore {
        // A note here says that the index won over `FMGREP_SERVER`.
        return Err(match (note, env()) {
            (Some(_), Ok(Some(addr))) => local_index_answers(&found, &addr),
            _ => NEEDS_SERVER.to_owned(),
        });
    }
    if let Some(note) = note {
        fmgrep_index::eprintln_whole!(
            "warning: Using local index {}{note}",
            found.index_dir.display()
        );
    }
    local(found, p, typed, s.json, out, retain)
}

/// Why a search with `--ignore-local-changes` fails that no server answers.
const NEEDS_SERVER: &str = "error: --ignore-local-changes needs --server ADDR or FMGREP_SERVER";

/// Why a search with `--ignore-local-changes` fails when the local index
/// `found` wins over the server at `addr`: the flag asks for that server's
/// answer alone, and a local index searches the checkout as it is.
fn local_index_answers(found: &Located, addr: &str) -> String {
    format!(
        "error: the local index {} wins over the server at {addr} (FMGREP_SERVER), and \
         --ignore-local-changes needs the server's answer; pass --server {addr} to search it",
        found.index_dir.display()
    )
}

/// What the executable keeps mapped until its search output is flushed.
type LocalState = (Option<(DocfmIndex, Loaded)>, Manifest);

/// A search of the index already located at `found`. With `retain`, the
/// index, the loaded state and the manifest are left there for the caller to
/// keep, not dropped.
fn local(
    found: Located,
    mut p: QueryParams,
    typed: &[String],
    json: bool,
    out: &mut dyn Write,
    retain: Option<&mut Option<LocalState>>,
) -> Result<Outcome, String> {
    // Finding the index ran before this: its time is in no span.
    crate::verbose::record_spans();
    let _span = tracing::info_span!("search").entered();
    let manifest = open_index(&found)?;
    let tree = tree_of(&found, &manifest, typed);
    rebase(
        &mut p,
        typed,
        tree.as_deref(),
        git_commit_of(&manifest),
        false,
    )?;
    p.scope(tree.as_deref());
    let req = p.request(&found.index_dir, &manifest, root_of(&found, &manifest))?;
    let mut state = None;
    let report = render(&p, json, out, |sink| {
        let mut left_out = Vec::new();
        // Only the shards of the files this search keeps are opened.
        let cover = req.cover();
        let loaded = cover.and_then(|cover| {
            load(
                req.index_dir,
                req.manifest,
                req.corpus_root,
                Ask::Load,
                None,
                cover.as_deref(),
                &mut left_out,
            )
        });
        print_diagnostics(std::mem::take(&mut left_out));
        let (index, loaded) = state.insert(loaded?);
        loaded.note_stale(&req.manifest.files);
        let report = answer_started(index, loaded, &req, sink, &mut left_out);
        print_diagnostics(left_out);
        report
    });
    drop(req);
    match retain {
        Some(retain) => *retain = Some((state, manifest)),
        None => {
            tracing::info_span!("drop").in_scope(|| drop(state));
            // Off the exit path: dropping a large tree's paths costs milliseconds.
            let _ = std::thread::Builder::new().spawn(move || drop(manifest));
        }
    }
    report.map(Outcome::Query)
}

/// What a load or a search left out, on stderr: the one place that prints
/// entries, in the order they were found.
fn print_diagnostics(left_out: Vec<Diagnostic>) {
    #[cfg(test)]
    crate::tests::note_entries(&left_out);
    for d in left_out {
        fmgrep_index::eprintln_whole!("{d}");
    }
}

/// What a search through a server has to say, kept until the server takes
/// its query: the first frame, or the result, prints it. A query that the
/// server refuses spoke of a commit it no longer serves: its
/// `HeldDiagnostics` is dropped, and what it holds with it.
#[derive(Default)]
struct HeldDiagnostics {
    entries: Vec<Diagnostic>,
    /// What runs once the entries print: it keeps the note of a reason said.
    said: baseline::Said,
    /// Whether the server took the query.
    printed: bool,
    /// Whether any printed entry was a `Diagnostic::Unsaved`.
    unsaved: bool,
}

impl HeldDiagnostics {
    /// Print what is not printed yet, then run `said`.
    fn print(&mut self) {
        self.unsaved |= self
            .entries
            .iter()
            .any(|d| matches!(d, Diagnostic::Unsaved(_)));
        print_diagnostics(std::mem::take(&mut self.entries));
        self.printed = true;
        if let Some(said) = self.said.take() {
            said();
        }
    }
}

/// A search through `server`, on `conn`. With `ignore`
/// (`--ignore-local-changes`), the server's answer alone, and no look at
/// the checkout's changes.
///
/// From a git checkout, the served commit of each status is pinned for
/// the next search. A search that finds a pin of a commit asks for no
/// status. It searches as with a status of that commit: a search from a
/// checkout reads only the format and the commit of a status, and a
/// server of another commit or format refuses its pinned query before it
/// searches. Its lines on stderr are kept in a [`HeldDiagnostics`] until the
/// server answers. When the server refuses, or the search fails before an answer,
/// the client asks for the status. If the status has the pinned commit,
/// the lines print and the search ends as it would have; else they are
/// dropped, and the search runs again as one without a pin.
fn client(
    server: &Server,
    mut conn: Conn,
    ignore: bool,
    p: QueryParams,
    typed: &[String],
    json: bool,
    out: &mut dyn Write,
) -> Result<Outcome, String> {
    use crate::source::Pinned;
    let cwd = std::fs::canonicalize(".").unwrap_or_else(|_| PathBuf::from(&p.cwd));
    let top = checkout::top(&cwd);
    let had =
        (top.as_deref()).map(|top| crate::source::pinned(top, &server.addr, checkout::full_id));
    let mut search =
        |conn: &mut Conn, status: &ServeStatus, p: QueryParams, held: &mut HeldDiagnostics| {
            answer(
                server, conn, status, &cwd, ignore, p, typed, json, out, held,
            )
        };
    let mut held = HeldDiagnostics::default();
    let status = match &had {
        Some(Pinned::Commit(id)) => {
            if crate::verbose::verbose() {
                let pin = (top.as_deref()).and_then(crate::source::record_path);
                let pin = pin.map_or_else(|| "none".to_owned(), |p| p.display().to_string());
                held.entries.push(Diagnostic::Note(format!(
                    "sent the query pinned to the served commit {}, which the pin {pin} keeps, \
                     with no status request",
                    checkout::short(id)
                )));
            }
            let tried = search(&mut conn, &ServeStatus::pinned(id), p.clone(), &mut held);
            if held.printed || tried.is_ok() {
                held.print();
                return tried;
            }
            let status = serve::status_on(&mut conn)
                .and_then(|status| same_format(server, status.format).map(|()| status));
            match status {
                Ok(status) if checkout::pin_of(&status) == Some(id) => {
                    let why = "the search failed before a result came";
                    held.entries.extend(asked(server, why));
                    held.print();
                    return tried;
                }
                Ok(status) => {
                    // What was held spoke of a commit the server no longer
                    // serves.
                    held = HeldDiagnostics::default();
                    let short = checkout::short(id);
                    let why = format!("it no longer serves {short}, the commit that the pin keeps");
                    print_diagnostics(asked(server, &why).into_iter().collect());
                    status
                }
                Err(e) => return Err(e),
            }
        }
        other => {
            match other {
                Some(Pinned::Damaged(why)) => {
                    fmgrep_index::eprintln_whole!("warning: {why}; asked {server} for its status")
                }
                // Outside a checkout no pin applies: no note.
                None => {}
                Some(_) => print_diagnostics(
                    asked(server, "no pin of an earlier search")
                        .into_iter()
                        .collect(),
                ),
            }
            let status = serve::status_on(&mut conn)?;
            same_format(server, status.format)?;
            status
        }
    };
    let answered = search(&mut conn, &status, p, &mut held);
    held.print();
    // After the search, so that a record that cannot be saved says so first,
    // and once: a pin that cannot be saved then says nothing.
    let now = checkout::pin_of(&status);
    let kept = match &had {
        Some(Pinned::Commit(id)) => now == Some(id.as_str()),
        Some(Pinned::Missing) => now.is_none(),
        _ => false,
    };
    if let Some(top) = top.filter(|_| !kept)
        && let Err(line) = crate::source::pin(&top, &server.addr, now)
        && !held.unsaved
    {
        fmgrep_index::eprintln_whole!("warning: {line}");
    }
    answered
}

/// Under `FMGREP_VERBOSE`, the note that a search asked `server` for its
/// status, and `why`.
fn asked(server: &Server, why: &str) -> Option<Diagnostic> {
    (crate::verbose::verbose())
        .then(|| Diagnostic::Note(format!("asked {server} for its status ({why})")))
}

/// A search through `server` of `status`, on `conn`, from the canonical
/// `cwd`; PATHs resolve against the served tree, unless the cwd is in a
/// checkout and the server serves a commit. What it has to say goes to
/// `held`.
#[allow(clippy::too_many_arguments)]
fn answer(
    server: &Server,
    conn: &mut Conn,
    status: &ServeStatus,
    cwd: &Path,
    ignore: bool,
    mut p: QueryParams,
    typed: &[String],
    json: bool,
    out: &mut dyn Write,
    held: &mut HeldDiagnostics,
) -> Result<Outcome, String> {
    let mut ours = None;
    let mut plan = match ignore {
        true => checkout::Plan::Ignored,
        false => checkout::plan(server, status, cwd),
    };
    let degraded = |why: String| {
        Diagnostic::Warning(format!(
            "local changes are ignored ({why}); these results are the server's alone; use \
             --ignore-local-changes to avoid this warning"
        ))
    };
    // PATHs in another checkout than the cwd's: the search runs as from
    // there when it has the served commit, and says so when none has.
    if !ignore
        && !matches!(plan, checkout::Plan::Checkout { .. })
        && let Some(nested) =
            paths_checkout(typed).filter(|t| Some(t) != checkout::top(cwd).as_ref())
        && status.commit.is_some()
    {
        match checkout::plan(server, status, &nested) {
            own @ checkout::Plan::Checkout { .. } => plan = own,
            checkout::Plan::Degraded(own) => {
                if let checkout::Plan::Degraded(why) = plan {
                    held.entries.push(degraded(why));
                }
                return Err(format!(
                    "error: {} is in another checkout, at {}: {own}",
                    typed[0],
                    nested.display()
                ));
            }
            _ => {}
        }
    }
    // From a checkout of the served commit, the client applies its own
    // global excludes file to the server's answer; elsewhere it does not.
    // A files-layout server that serves no commit reads the tree it serves,
    // so from inside that tree the search is the one rg makes: no warning.
    let reads_here = status.commit.is_none()
        && !status.store_docs
        && std::fs::canonicalize(&status.root).is_ok_and(|t| cwd.starts_with(t));
    if matches!(plan, checkout::Plan::Plain | checkout::Plan::Degraded(_))
        && !reads_here
        && let Some(g) = checkout::global_excludes()
        && std::fs::metadata(&g).is_ok_and(|m| m.is_file())
        && !ignore::gitignore::Gitignore::new(&g).0.is_empty()
    {
        held.entries.push(Diagnostic::Warning(format!(
            "the global excludes file {} is not applied to the server's answer; the server \
             applied its own when it indexed",
            g.display()
        )));
    }
    match plan {
        // The checkout holds the served commit: PATHs and the cwd are
        // resolved here, against its top, and its changes searched here.
        checkout::Plan::Checkout { top, commit } => {
            rebase_into(&mut p, typed, &top, "checkout")?;
            p.scope(Some(&top));
            // Only the verbose note counts the files that a filter keeps.
            let filter = crate::verbose::verbose().then(|| p.filter().ok().flatten());
            let filter = filter.flatten();
            match baseline::skip_list(&top, &commit, filter.as_ref(), &mut held.entries) {
                Ok((skip, local, said)) => {
                    held.said = said;
                    ours = Some((top, (skip, local)));
                }
                Err(why) => held.entries.push(degraded(why)),
            }
            p.commit = Some(commit);
        }
        plan => {
            let pinned = match plan {
                checkout::Plan::Degraded(why) => {
                    held.entries.push(degraded(why));
                    checkout::top(cwd).zip(status.commit.as_ref())
                }
                checkout::Plan::Ignored => checkout::top(cwd).zip(status.commit.as_ref()),
                _ => None,
            };
            match pinned {
                // A checkout that lacks the served commit, or where git
                // cannot run, is still where the developer is: PATHs and
                // the cwd resolve against its top, and the commit pins the
                // query, which the server then scopes by its PATHs alone.
                // A server that serves no commit gives no sign that the
                // checkout is of its tree.
                Some((top, commit)) => {
                    rebase_into(&mut p, typed, &top, "checkout")?;
                    p.scope(Some(&top));
                    p.commit = Some(commit.id.clone());
                }
                None => {
                    let root = Path::new(&status.root);
                    let tree = served_tree(root, status.store_docs);
                    rebase(&mut p, typed, tree, checkout::pin_of(status), true)?;
                }
            }
        }
    }
    p.stream = true;
    p.format = Some(MANIFEST_FORMAT);
    let answered = match ours {
        // The client's own files go between the server's: it needs each
        // file of the server's in a frame of its own.
        Some((top, (skip, local))) if !local.files.is_empty() => {
            merged(conn, p, &top, skip, &local, json, out, held)
        }
        // The server's files only, those on the skip list (deleted
        // files) left out: its output is the search's.
        ours => {
            // Counts have no output to copy.
            p.rendered = p.mode != Mode::Counts;
            if let Some((_, (skip, _))) = ours {
                p.skip = skip;
            }
            serve::rendered(conn, &p, None, json, out, held)
        }
    };
    answered
        .map(Outcome::Query)
        .map_err(|e| moved(server, conn.code(), e))
}

/// `report`, unless the filter of `p` kept the search from every file:
/// then the error of a local search that searched none, before anything
/// is printed.
fn searched(report: OutputReport, p: &QueryParams) -> Result<OutputReport, String> {
    if report.none_searched
        && let Some(filter) = p.filter()?
    {
        return Err(crate::query::none_searched(&filter));
    }
    Ok(report)
}

/// `p` answered by the client for its files `local` under `top`, and by
/// the server for every other file, the skip list `skip` left out; the
/// files printed in path order. What the client's part leaves out goes to
/// `held`. When none of the client's files matched, the server's output is
/// the search's: it is copied as it is, as for a checkout with no change.
#[allow(clippy::too_many_arguments)]
fn merged(
    conn: &mut Conn,
    mut p: QueryParams,
    top: &Path,
    skip: Vec<String>,
    local: &checkout::Local,
    json: bool,
    out: &mut dyn Write,
    held: &mut HeldDiagnostics,
) -> Result<OutputReport, String> {
    let manifest = Manifest::empty(top);
    let req = p.request(Path::new(""), &manifest, Some(top))?;
    let part = merge::part(&req, p.stats, top, local, &mut held.entries)?;
    p.skip = skip;
    if p.mode != Mode::Counts && !part.has_matches() {
        p.rendered = true;
        if p.rendered_corpus() {
            p.render_corpus = Some(part.corpus()).filter(|&c| c != (0, 0));
        }
        return serve::rendered(conn, &p, Some(&part), json, out, held);
    }
    render(&p, json, out, |sink| {
        let mut both = merge::Merge::new(sink, &part);
        let server = serve::remote(conn, &p, &mut both, held)?;
        searched(merge::report(server, &part.report), &p)
    })
}

/// Refuse a server whose index format is not this fmgrep's, or that
/// reports none.
fn same_format(server: &Server, format: Option<u32>) -> Result<(), String> {
    match format {
        Some(MANIFEST_FORMAT) => Ok(()),
        Some(other) => Err(format!(
            "error: {server} serves an index of format {other}; this fmgrep reads format \
             {MANIFEST_FORMAT} (use one fmgrep version on both sides)"
        )),
        None => Err(format!(
            "error: {server} reports no index format; it is older than this fmgrep (use one \
             fmgrep version on both sides)"
        )),
    }
}

/// A query error `e` of code `code`, or the server's index change it means.
fn moved(server: &Server, code: Option<i64>, e: String) -> String {
    match code {
        Some(serve::OTHER_INDEX) => {
            format!("error: {server} changed its index during this search; run the search again")
        }
        _ => e,
    }
}

/// The tree a server's PATHs are relative to.
fn served_tree(root: &Path, store_docs: bool) -> Option<&Path> {
    match store_docs {
        true => root.parent().filter(|_| root.ends_with(INDEX_DIR)),
        false => Some(root),
    }
}

/// Parse and run `args` (argv without the binary name), writing output to
/// `out`. `serve --stdio` and `--expr-json -` read `input`; `tty` resolves
/// `--color auto`. `FMGREP_SERVER` is not read: a developer's value never
/// reaches the tests.
#[cfg(test)]
pub fn dispatch_to(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
) -> Result<Outcome, String> {
    dispatch_in(args, input, out, tty, true, || Ok(None), None)
}

/// [`dispatch_to`] with empty input, discarded output, and a search with no
/// mode flag driving counts.
#[cfg(test)]
pub fn dispatch(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
) -> Result<Outcome, String> {
    let (mut input, mut out) = (std::io::empty(), std::io::sink());
    dispatch_in(args, &mut input, &mut out, false, false, || Ok(None), None)
}

/// Reads `FMGREP_SERVER`, when a search needs it.
type Env = fn() -> Result<Option<String>, String>;

/// `FMGREP_SERVER`: unset when empty.
fn server_env() -> Result<Option<String>, String> {
    match std::env::var_os("FMGREP_SERVER") {
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => (v.into_string())
            .map(Some)
            .map_err(|v| format!("error: FMGREP_SERVER={v:?} is not UTF-8")),
        None => Ok(None),
    }
}

/// [`dispatch_to`], with `env` reading `FMGREP_SERVER`.
fn dispatch_in(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
    printing: bool,
    env: Env,
    retain: Option<&mut Option<LocalState>>,
) -> Result<Outcome, String> {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => {
            print::line(out, e.to_string().trim_end())?;
            return Ok(Outcome::Done);
        }
        Err(e) => return Err(refusal(&e).unwrap_or_else(|| e.to_string().trim_end().to_owned())),
    };
    let verbose = matches!(&cli.command, Some(Command::Index(a)) if a.verbose);
    crate::verbose::set_verbose(verbose).map_err(|e| format!("error: {e}"))?;
    match &cli.command {
        Some(Command::Index(a)) => {
            let summary = run_index(&IndexRequest {
                folder: &a.path,
                output: a.output.as_deref(),
                store_docs: a.store_docs,
                require_commit: a.require_served_commit,
            })?;
            print::index_summary(out, a.json, &summary)?;
            Ok(Outcome::Index(summary))
        }
        Some(Command::Serve(a)) => serve(a, input, out),
        Some(Command::Status(a)) => status(a, env, out),
        Some(Command::Trust(a)) => {
            print::line(out, &trust::add(&a.host)?)?;
            Ok(Outcome::Done)
        }
        None => search(&cli.search, env, input, out, tty, printing, retain),
    }
}

/// The error of an rg flag that no index can honour, which clap met as an
/// unknown argument of a search: what the index lacks, and rg to use instead.
/// `fmgrep index --hidden` is clap's error: rg builds no index.
fn refusal(e: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if e.kind() != ErrorKind::UnknownArgument {
        return None;
    }
    // The usage line is `fmgrep [OPTIONS] ...` for a search, `fmgrep index ...`
    // for a subcommand.
    let usage = e.get(ContextKind::Usage).map(ToString::to_string);
    let word = usage.as_deref().and_then(|u| u.split_whitespace().nth(2));
    if word.is_some_and(|w| !w.starts_with(['[', '<'])) {
        return None;
    }
    match e.get(ContextKind::InvalidArg)? {
        ContextValue::String(flag) => args::unindexable(flag),
        _ => None,
    }
}

/// `run`'s matches printed as `p` asks: rg's human format, a counts summary,
/// or under `--json` rg's event stream or the wire report.
fn render(
    p: &QueryParams,
    json: bool,
    out: &mut dyn Write,
    run: impl FnOnce(&mut dyn MatchSink) -> Result<OutputReport, String>,
) -> Result<OutputReport, String> {
    Ok(match p.mode {
        Mode::JsonMatches => {
            let mut sink = JsonSink::new(out);
            let report = run(&mut sink)?;
            sink.finish()?;
            report
        }
        _ if json => {
            let report = run(&mut Discard)?;
            print::query_report(out, &report)?;
            report
        }
        Mode::Counts => {
            let report = run(&mut Discard)?;
            print::counts_summary(out, &report)?;
            report
        }
        _ => {
            let mut writer = MatchWriter::new(out, p.output_config());
            let report = run(&mut writer)?;
            writer.finish()?;
            report
        }
    })
}

/// Run the process argv and print the result.
///
/// Exit codes, as rg's: 0 success, 1 a search that matched nothing or an IO
/// failure writing output, 2 bad argv / unreadable input / build refusal. A
/// closed pipe is not a failure.
pub fn run() {
    let code = run_stdio(None);
    if code != 0 {
        std::process::exit(code);
    }
}

/// [`run`] for the executable, which exits when the output is flushed: the
/// process reclaims the index, the loaded state and the manifest of a search
/// instead of unmapping them one by one.
#[doc(hidden)]
pub fn run_oneshot() -> ! {
    let mut retained = None;
    let code = run_stdio(Some(&mut retained));
    std::mem::forget(retained);
    std::process::exit(code);
}

fn run_stdio(retain: Option<&mut Option<LocalState>>) -> i32 {
    crate::verbose::start_clock();
    fmgrep_index::hooks::use_environment();
    let tty = std::io::stdout().is_terminal();
    let mut out = std::io::BufWriter::with_capacity(64 << 10, std::io::stdout().lock());
    let mut input = std::io::stdin().lock();
    let args = std::env::args_os().skip(1);
    let dispatched = dispatch_in(args, &mut input, &mut out, tty, true, server_env, retain);
    let mut result = dispatched.map(|o| match o {
        Outcome::Query(r) => r
            .queries
            .iter()
            .any(|q| q.total_matches > 0 || q.docs_matched > 0),
        _ => true,
    });
    // Flush on every path: a failed run must still end on a whole line.
    // A closed pipe left the writer silent; nothing else may be.
    if let Err(e) = tracing::info_span!("flush").in_scope(|| out.flush())
        && e.kind() != std::io::ErrorKind::BrokenPipe
        && result.is_ok()
    {
        result = Err(format!("{WRITE_FAILED} output: {e}"));
    }
    // A failed flush leaves bytes buffered: do not retry it on drop.
    drop(out.into_parts());
    crate::verbose::print_spans();
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(m) => {
            fmgrep_index::eprintln_whole!("{m}");
            if m.starts_with(WRITE_FAILED) { 1 } else { 2 }
        }
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use crate::manifest::Commit;

    /// Only a git commit by its full id can be asked for in an error.
    #[test]
    fn only_a_full_git_id_is_asked_for() {
        let mut m = Manifest::empty(Path::new("/x"));
        let mut id = |vcs: &str, id: &str| {
            m.commit = Some(Commit {
                vcs: vcs.into(),
                id: id.into(),
            });
            git_commit_of(&m).map(str::to_owned)
        };
        let full = "a".repeat(40);
        assert_eq!(id("git", &full), Some(full.clone()));
        assert_eq!(id("git", "HEAD"), None);
        assert_eq!(id("hg", &full), None);
    }
}
