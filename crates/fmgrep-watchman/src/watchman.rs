//! A watchman daemon, started by its own client when none runs: a token is
//! the daemon's socket plus a clock of a watch on the root or above it. A
//! later search asks one question, [`Watchman::warm`]: what changed since a
//! token, answered with the next one. Where no watch covers the root,
//! `watch-project` adds one; watchman sends its answer once the crawl of the
//! tree ends, so a short deadline gives up on the answer but not on the
//! watch. A clock answered during a crawl, its tail included, is the crawl's
//! tick, synced or not; files changed then get that tick too, so a query
//! since it misses them. Each batch after a crawl ticks first, so a new token
//! is a synced clock past a clock read just before it; one equal to it, or a
//! clock that does not sync in time, gives none. Connects and calls share
//! one deadline, and each failure says why.

use std::cell::{Cell, RefCell};
use std::io::{BufRead as _, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::Token;
use crate::client::Conn;
use crate::poison;

pub struct Watchman {
    sock: PathBuf,
    deadline: Instant,
    budget: Duration,
    /// A call failed for want of time, or during a crawl: later it may
    /// answer.
    late: Cell<bool>,
    /// A call hit a poisoned daemon or its own open-file limit: nothing
    /// more can be asked of it, and why.
    fatal: RefCell<Option<String>>,
    /// How many inotify instances the system allows; none when not known.
    inotify: Option<usize>,
    /// A server's: each reason speaks of its queries, not of searches.
    served: bool,
    /// The connection of this search, once it has made one.
    conn: RefCell<Option<Conn>>,
}

impl Watchman {
    /// Every connect and call within `budget` from now.
    pub fn at(sock: PathBuf, budget: Duration) -> Self {
        Self {
            sock,
            deadline: Instant::now() + budget,
            budget,
            late: Cell::new(false),
            fatal: RefCell::new(None),
            inotify: poison::inotify_instances(),
            served: false,
            conn: RefCell::new(None),
        }
    }

    /// The same, for a server if `served`.
    pub fn served(self, served: bool) -> Self {
        Self { served, ..self }
    }

    /// Whether a call failed for want of time or during a crawl.
    pub fn late(&self) -> bool {
        self.late.get()
    }

    /// Whether a call hit a poisoned daemon or watchman's own open-file
    /// limit. Every call after it fails with the same reason, without
    /// asking the daemon: it cannot answer, and asking again is no use.
    pub fn fatal(&self) -> bool {
        self.fatal.borrow().is_some()
    }

    /// The most inotify instances the system allows, for the guard that
    /// refuses a new watch near it; the system's by default (Linux).
    pub fn inotify_instances(self, max: Option<usize>) -> Self {
        Self {
            inotify: max,
            ..self
        }
    }

    /// The daemon of socket `given` (`$WATCHMAN_SOCK`, say), else the socket
    /// that `program get-sockname` gives within `find_wait`; calls get
    /// `budget` after that.
    pub fn find(
        given: Option<PathBuf>,
        program: &Path,
        find_wait: Duration,
        budget: Duration,
    ) -> Result<Self, String> {
        match given {
            Some(sock) => Ok(Self::at(sock, budget)),
            None => Ok(Self::at(Self::detect(program, find_wait)?, budget)),
        }
    }

    /// Asks `program` for the socket. Without `--no-spawn` the client
    /// starts the daemon when none runs, and answers once it listens. The
    /// reply is read on a helper thread, as a daemon could hold the pipe; a
    /// child still running at the deadline is killed, and a daemon it
    /// started keeps starting.
    pub fn detect(program: &Path, budget: Duration) -> Result<PathBuf, String> {
        let deadline = Instant::now() + budget;
        let mut child = Command::new(program)
            .args(["--no-pretty", "get-sockname"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run watchman ({e}); install watchman"))?;
        let (tx, rx) = mpsc::channel();
        let stdout = child.stdout.take();
        std::thread::spawn(move || {
            let mut line = String::new();
            if let Some(stdout) = stdout {
                let _ = BufReader::new(stdout).read_line(&mut line);
            }
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => {
                    let _ = (child.kill(), child.wait());
                    break None;
                }
            }
        };
        let Ok(line) = line else {
            return Err(format!(
                "watchman get-sockname did not answer within {} ms",
                budget.as_millis()
            ));
        };
        let reply = serde_json::from_str::<Value>(&line).ok();
        let sock = reply.and_then(|r| Some(PathBuf::from(r.get("sockname")?.as_str()?)));
        sock.ok_or_else(|| match status {
            Some(status) => format!("watchman get-sockname failed ({status})"),
            None => "watchman get-sockname sent no socket".to_owned(),
        })
    }

    /// The watch on `root` or the deepest above it, and `root` relative to
    /// it. Without one, asks watchman to watch `root` and waits for the
    /// answer, sent once the crawl ends, until the deadline only; the watch
    /// stays either way.
    pub fn watch(&self, root: &Path) -> Result<(String, String), String> {
        let list = self.call(&json!(["watch-list"]), root)?;
        let roots: Vec<&str> = (list.get("roots").and_then(Value::as_array))
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let found = roots
            .iter()
            .filter_map(|w| Some((*w, root.strip_prefix(w).ok()?.to_str()?)))
            .max_by_key(|(w, _)| w.len());
        if let Some((watch, relative)) = found {
            return Ok((watch.to_owned(), relative.to_owned()));
        }
        // A new watch takes an inotify instance: past the limit watchman is
        // poisoned for every tool, so it is not asked.
        if let Some(why) = self
            .inotify
            .and_then(|max| poison::too_many_watches(roots.len(), max, root))
        {
            return Err(why);
        }
        let project = match self.call(&json!(["watch-project", root]), root) {
            Err(_) if self.late() => return Err(asked(root, self.served)),
            project => project?,
        };
        let watch = project.get("watch").and_then(Value::as_str);
        let relative = project.get("relative_path").and_then(Value::as_str);
        match watch {
            Some(watch) => Ok((watch.to_owned(), relative.unwrap_or("").to_owned())),
            None => Err("watchman sent no watch".to_owned()),
        }
    }

    /// Three quarters of what is left of the budget, at least 1 ms, for
    /// `sync_timeout`: a sync that fails says why before the deadline, and
    /// one that succeeds leaves time for the reply.
    fn sync_ms(&self) -> u64 {
        let left = self.deadline.saturating_duration_since(Instant::now()) * 3 / 4;
        u64::try_from(left.as_millis()).unwrap_or(u64::MAX).max(1)
    }

    /// A clock of `watch`: synced, or the tick it has now.
    fn clock(&self, watch: &str, root: &Path, synced: bool) -> Result<String, String> {
        let command = match synced {
            true => json!(["clock", watch, {"sync_timeout": self.sync_ms()}]),
            false => json!(["clock", watch]),
        };
        let reply = self.call(&command, root)?;
        let clock = reply.get("clock").and_then(Value::as_str);
        clock
            .map(str::to_owned)
            .ok_or_else(|| "watchman sent no clock".to_owned())
    }

    /// A token for now, of the watch covering `root`. Refused when an
    /// `ignore_dirs` entry would hide changes under it, or when the synced
    /// clock does not come in time or shares the tick of the one before it
    /// (a crawl's).
    pub fn mark(&self, root: &Path) -> Result<Token, String> {
        let (watch, relative) = self.watch(root)?;
        let config = self.call(&json!(["get-config", watch]), root)?;
        if let Some(ignores) = config.pointer("/config/ignore_dirs")
            && hides(ignores, &relative)
        {
            return Err(format!(
                "watchman's ignore_dirs hide part of {}",
                root.display()
            ));
        }
        let first = self.clock(&watch, root, false)?;
        let clock = self.clock(&watch, root, true)?;
        if !ticked(&first, &clock) {
            self.late.set(true);
            return Err(format!("watchman is still crawling {}", root.display()));
        }
        Ok(Token {
            sock: self.sock_str()?,
            watch,
            relative,
            clock,
        })
    }

    /// A new token for now, and the paths under `root` that changed since
    /// `token`'s clock, in two calls on one connection: a clock, then a
    /// synced query, whose own clock is the new token. `exclude`, a watchman
    /// expression evaluated case-sensitively, names the paths the answer leaves
    /// out. Refused on a fresh
    /// instance (a restart, the watch added again, or deleted files pruned
    /// since; a recrawl is not one, it names what it statted), and when the
    /// query's clock shares the tick of the one before it (a crawl's tail).
    pub fn warm(
        &self,
        token: &Token,
        root: &Path,
        exclude: Option<&Value>,
    ) -> Result<(Token, Vec<String>), String> {
        watches(token, root)?;
        // A watch that is gone is as good as a restart: the caller takes a
        // token, which adds it again.
        let first = self.clock(&token.watch, root, false);
        let first = first.map_err(|e| match e == not_watching(root) {
            true => self.restarted(),
            false => e,
        })?;
        let mut query = json!({
            "since": token.clock,
            "fields": ["name"],
            "empty_on_fresh_instance": true,
            "sync_timeout": self.sync_ms(),
        });
        if !token.relative.is_empty() {
            query["relative_root"] = json!(token.relative);
        }
        if let Some(exclude) = exclude {
            query["case_sensitive"] = json!(true);
            query["expression"] = json!(["not", exclude]);
        }
        let reply = self.call(&json!(["query", token.watch, query]), root)?;
        if reply.get("is_fresh_instance").and_then(Value::as_bool) != Some(false) {
            return Err(self.restarted());
        }
        let clock = reply.get("clock").and_then(Value::as_str);
        let clock = clock.ok_or("watchman sent no clock")?;
        if !ticked(&first, clock) {
            self.late.set(true);
            return Err(format!("watchman is still crawling {}", root.display()));
        }
        let files = reply.get("files").and_then(Value::as_array);
        let files = files
            .and_then(|f| f.iter().map(|f| f.as_str().map(str::to_owned)).collect())
            .ok_or("watchman sent a malformed file list")?;
        let next = Token {
            sock: self.sock_str()?,
            clock: clock.to_owned(),
            ..token.clone()
        };
        Ok((next, files))
    }

    /// Relative paths below `root` of every ignore file held in watchman's
    /// memory, excluding `.git` trees: git omits ignore files it ignores, while
    /// the walk reads them.
    pub fn ignore_files(&self, token: &Token, root: &Path) -> Option<Vec<String>> {
        watches(token, root).ok()?;
        let mut query = json!({
            "glob": crate::prune::IGNORE_FILES.map(|f| format!("**/{f}")),
            "glob_includedotfiles": true,
            "fields": ["name"],
            "expression": exclude_vcs_expr(),
            "sync_timeout": 0,
        });
        if !token.relative.is_empty() {
            query["relative_root"] = json!(token.relative);
        }
        let reply = self
            .call(&json!(["query", token.watch, query]), root)
            .ok()?;
        let arr = reply.get("files").and_then(Value::as_array)?;
        arr.iter().map(|f| f.as_str().map(str::to_owned)).collect()
    }

    /// Why a token cannot be used again.
    fn restarted(&self) -> String {
        let last = match self.served {
            true => "the server last asked it",
            false => "the last search",
        };
        format!("watchman restarted, added the watch again or pruned deleted files since {last}")
    }

    fn sock_str(&self) -> Result<String, String> {
        let sock = self.sock.to_str();
        sock.map(str::to_owned)
            .ok_or_else(|| "the watchman socket is not UTF-8".to_owned())
    }

    /// A failed call's reason. Watchman words a sync that timed out as
    /// "synchronization failed: ... timed out" or as "syncToNow: timed out
    /// waiting for cookie file ...", depending on where it gave up.
    fn why(&self, root: &Path, error: String) -> String {
        let crawling = ["performing initial crawl", "re-crawling"];
        let sync = ["synchronization failed", "syncToNow"];
        if poison::poisoned(&error) {
            // Before the other texts: the path that triggered it may hold them.
            let said = poison::explain(&error).unwrap_or(error);
            *self.fatal.borrow_mut() = Some(said.clone());
            said
        } else if crawling.iter().any(|c| error.contains(c)) {
            self.late.set(true);
            format!("watchman is still crawling {}", root.display())
        } else if sync.iter().any(|s| error.contains(s)) && error.contains("timed out") {
            self.late.set(true);
            self.too_late()
        } else if error.contains("is not watched") {
            not_watching(root)
        } else if let Some(said) = poison::explain(&error) {
            if poison::lasting(&error) {
                *self.fatal.borrow_mut() = Some(said.clone());
            }
            said
        } else {
            error
        }
    }

    fn too_late(&self) -> String {
        format!(
            "watchman did not answer within {} ms",
            self.budget.as_millis()
        )
    }

    /// One command's reply, or why there is none.
    fn call(&self, command: &Value, root: &Path) -> Result<Value, String> {
        if let Some(why) = self.fatal.borrow().as_ref() {
            return Err(why.clone());
        }
        let left = self.deadline.checked_duration_since(Instant::now());
        match left.map(|_| self.exchange(command)) {
            Some(Ok(reply)) => reply.map_err(|e| self.why(root, format!("watchman: {e}"))),
            Some(Err(e)) if Instant::now() < self.deadline => Err(e),
            _ => {
                self.late.set(true);
                Err(self.too_late())
            }
        }
    }

    /// The reply, an error in it, or why there is neither. The connection
    /// is kept for the next call; one that the daemon had closed since is
    /// opened again, once.
    fn exchange(&self, command: &Value) -> Result<Result<Value, String>, String> {
        let kept = self.conn.borrow_mut().take();
        let reused = kept.is_some();
        let mut conn = match kept {
            Some(conn) => conn,
            None => Conn::open(&self.sock, self.deadline)?,
        };
        let mut reply = conn.call(command);
        if reused && matches!(&reply, Err(f) if f.closed) {
            conn = Conn::open(&self.sock, self.deadline)?;
            reply = conn.call(command);
        }
        match reply {
            Ok(reply) => {
                *self.conn.borrow_mut() = Some(conn);
                Ok(reply)
            }
            Err(fail) => Err(format!("watchman: {}", fail.text)),
        }
    }
}

/// Whether [`Watchman::find`] failed with `why` for want of time only.
pub fn late_find(why: &str) -> bool {
    why.starts_with("watchman get-sockname did not answer within")
}

fn not_watching(root: &Path) -> String {
    format!("watchman is not watching {}", root.display())
}

/// Why a search, or a server if `served`, that asked watchman to watch
/// `root` just now cannot use it.
fn asked(root: &Path, served: bool) -> String {
    let next = match served {
        true => "the next query asks it again",
        false => "later searches ask it once its crawl ends",
    };
    format!("fmgrep asked watchman to watch {}; {next}", root.display())
}

fn watches(token: &Token, root: &Path) -> Result<(), String> {
    let watched = Path::new(&token.watch).join(&token.relative);
    if watched.components().ne(root.components()) {
        return Err("the token watches another root".to_owned());
    }
    Ok(())
}

/// Expression excluding `.git` metadata trees while keeping `.gitattributes`,
/// `.gitignore`, and `.gitmodules`.
fn exclude_vcs_expr() -> Value {
    let mut any = vec![json!("anyof")];
    for p in [".git", ".git/**", "**/.git", "**/.git/**"] {
        any.push(json!(["match", p, "wholename", {"includedotfiles": true}]));
    }
    json!(["not", any])
}

/// Whether clock `b` is of `a`'s instance with a later tick; a clock is
/// `c:<start>:<pid>:<root number>:<tick>`.
pub fn ticked(a: &str, b: &str) -> bool {
    let split = |c: &str| {
        let (instance, tick) = c.rsplit_once(':')?;
        Some((instance.to_owned(), tick.parse::<u64>().ok()?))
    };
    matches!((split(a), split(b)), (Some((ia, ta)), Some((ib, tb))) if ia == ib && tb > ta)
}

/// Whether an `ignore_dirs` entry (watch-relative) is at, under or above
/// the tree at `relative`; case-blind, as some filesystems are. An entry
/// that is not a plain relative path hides.
pub fn hides(ignores: &Value, relative: &str) -> bool {
    let parts = |p: &str| -> Option<Vec<String>> {
        Path::new(p)
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str().map(str::to_lowercase),
                _ => None,
            })
            .collect()
    };
    let (Some(tree), Some(ignores)) = (parts(relative), ignores.as_array()) else {
        return true;
    };
    ignores.iter().any(|d| {
        d.as_str()
            .and_then(parts)
            .is_none_or(|d| d.starts_with(&tree) || tree.starts_with(&d))
    })
}
