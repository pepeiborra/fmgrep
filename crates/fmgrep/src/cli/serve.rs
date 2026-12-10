//! `serve` and `--server`: newline-delimited JSON-RPC 2.0 over one loaded index.

use std::any::Any;
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

mod log;

use self::log::{Counted, Started, Tallied, Tally};
use super::frames::{FileFrames, Frame};
use super::params::{Mode, QueryParams};
use super::{Outcome, print, render};
use crate::expr::{REGEX_REFUSAL, TERMS_REFUSAL};
use crate::fetch::{Ask, Skip};
use crate::manifest::{Checked, DOCS_SHARD, Manifest};
use crate::merge::{self, Part};
use crate::output::WRITE_FAILED;
use crate::output::writer::Pipe;
use crate::query::{Loaded, answer, load};
use crate::remote::{Conn, RpcError};
use crate::sharded::DocfmIndex;
use crate::sink::{Discard, DocMatches, MatchSink};
use crate::source::DOCS_STAMPS;
use crate::wire::{MAX_SKIP, OutputReport, QueryReport, ServeStatus};

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const QUERY_FAILED: i64 = -32000;
/// A query pinned to another index format or served commit than this
/// server's.
pub const OTHER_INDEX: i64 = -32001;

/// A rendering mode's result: the local stdout, as `text` when it is UTF-8
/// and standard base64 `bytes` otherwise; neither when streamed.
#[derive(Serialize, Deserialize)]
struct Rendered {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes: Option<String>,
    report: OutputReport,
}

impl Rendered {
    fn new(out: Vec<u8>, report: OutputReport) -> Self {
        let (text, bytes) = match String::from_utf8(out) {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(crate::base64::encode(e.as_bytes()))),
        };
        Self {
            text,
            bytes,
            report,
        }
    }
}

const FRAME: usize = 64 << 10;
/// Room for the longest header in front of a frame.
const HEAD: usize = 8;

/// `rendered` output: `<len>\n<len bytes>` frames of at most [`FRAME`] bytes,
/// each one write.
struct Frames<'a> {
    out: &'a mut dyn Write,
    buf: Vec<u8>,
}

impl<'a> Frames<'a> {
    fn new(out: &'a mut dyn Write) -> Self {
        let mut buf = Vec::with_capacity(HEAD + FRAME);
        buf.resize(HEAD, 0);
        Self { out, buf }
    }

    fn emit(&mut self) -> std::io::Result<()> {
        let len = self.buf.len() - HEAD;
        if len == 0 {
            return Ok(());
        }
        let head = format!("{len}\n");
        let start = HEAD - head.len();
        self.buf[start..HEAD].copy_from_slice(head.as_bytes());
        let sent = self.out.write_all(&self.buf[start..]);
        self.buf.truncate(HEAD);
        sent
    }
}

impl Write for Frames<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = b.len().min(HEAD + FRAME - self.buf.len());
        self.buf.extend_from_slice(&b[..n]);
        if self.buf.len() == HEAD + FRAME {
            self.emit()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.emit()?;
        self.out.flush()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Answer {
    Report(OutputReport),
    Rendered(Rendered),
}

/// Adds the client's counts to the rendered statistics. The query log still
/// counts the files the server searched.
struct WithCorpus<'a> {
    inner: &'a mut dyn MatchSink,
    extra: (usize, u64),
}

impl MatchSink for WithCorpus<'_> {
    fn corpus(&mut self, docs: usize, bytes: u64) -> Result<(), String> {
        let (extra_docs, extra_bytes) = self.extra;
        let docs = docs
            .checked_add(extra_docs)
            .ok_or("error: render_corpus files overflow")?;
        let bytes = bytes
            .checked_add(extra_bytes)
            .ok_or("error: render_corpus bytes overflow")?;
        self.inner.corpus(docs, bytes)
    }

    fn term_start(&mut self, term: &str) -> Result<(), String> {
        self.inner.term_start(term)
    }

    fn doc(&mut self, m: DocMatches<'_>) -> Result<(), String> {
        self.inner.doc(m)
    }

    fn term_end(&mut self, report: &QueryReport) -> Result<(), String> {
        self.inner.term_end(report)
    }
}

/// What `serve` serves.
pub struct ServeRequest<'a> {
    pub index_dir: &'a Path,
    pub manifest: &'a Manifest,
    pub corpus_root: Option<&'a Path>,
    /// None: requests on the input, responses on the output.
    pub listen: Option<SocketAddr>,
    /// Ask watchman what changed, at start and before each query, for a
    /// files layout; else never.
    pub watch: bool,
    /// Print one JSON line on stderr for each request answered.
    pub log: bool,
}

struct Served<'m> {
    index: DocfmIndex,
    docs: Loaded,
    manifest: &'m Manifest,
    /// The manifest's paths, checked once at start.
    files: Checked<'m>,
    index_dir: &'m Path,
    root: PathBuf,
    /// The `status` reply, encoded once at start.
    status: Box<RawValue>,
    /// Whether each connection logs its requests.
    log: bool,
}

impl Served<'_> {
    /// Refuse a query pinned to another index format or served commit.
    fn pinned(&self, p: &QueryParams) -> Result<(), RpcError> {
        let ours = self.manifest.commit.as_ref().map(|c| c.id.as_str());
        let format_ok = p.format.is_none_or(|f| f == self.manifest.format);
        let commit_ok = p.commit.is_none() || p.commit.as_deref() == ours;
        if format_ok && commit_ok {
            return Ok(());
        }
        let format = self.manifest.format;
        let message = match ours {
            Some(id) => format!("this server serves commit {id} of index format {format}"),
            None => format!("this server serves no commit, of index format {format}"),
        };
        Err(RpcError {
            code: OTHER_INDEX,
            message,
        })
    }

    fn query(
        &self,
        p: &mut QueryParams,
        out: &mut dyn Write,
        tally: &mut Option<Tally>,
    ) -> Result<Answer, RpcError> {
        self.pinned(p)?;
        // A pinned query's cwd is in the client's checkout, not in the
        // served tree: its `paths` already say what to search.
        if p.commit.is_none() {
            p.scope(super::served_tree(&self.root, self.manifest.store_docs));
        }
        let skip = Skip::new(std::mem::take(&mut p.skip), self.files);
        let req = p
            .request(self.index_dir, self.manifest, None)
            .map_err(|message| RpcError {
                code: QUERY_FAILED,
                message,
            })?;
        let mut left_out = Vec::new();
        let checked = self.docs.recheck(self.files, &mut left_out);
        super::print_diagnostics(left_out);
        let checked = checked.map_err(|message| RpcError {
            code: QUERY_FAILED,
            message,
        })?;
        if checked {
            self.docs.note_added();
        }
        let mut loaded = self.docs.share();
        loaded.skip(skip);
        let (index, loaded) = (&self.index, &mut loaded);
        let mut run = |sink: &mut dyn MatchSink| {
            let mut left_out = Vec::new();
            let report = match tally.as_mut() {
                None => answer(index, loaded, &req, sink, &mut left_out),
                Some(tally) => {
                    let mut seen = Tallied { inner: sink, tally };
                    answer(index, loaded, &req, &mut seen, &mut left_out)
                }
            };
            super::print_diagnostics(left_out);
            report
        };
        let answered = match p.mode {
            Mode::Counts => run(&mut Discard).map(Answer::Report),
            // Output so far precedes an error, as in a local search.
            _ if p.stream && p.rendered => {
                let mut frames = Frames::new(out);
                let rendered = render(p, false, &mut frames, |sink| match p.render_corpus {
                    Some(extra) => run(&mut WithCorpus { inner: sink, extra }),
                    None => run(sink),
                });
                let sent = frames.flush();
                rendered.and_then(|report| {
                    sent.map_err(|e| format!("{WRITE_FAILED} matches: {e}"))?;
                    Ok(Answer::Rendered(Rendered {
                        text: None,
                        bytes: None,
                        report,
                    }))
                })
            }
            _ if p.stream => {
                let mut frames = FileFrames::new(out);
                let report = run(&mut frames);
                let sent = frames.flush();
                report.and_then(|report| {
                    sent?;
                    Ok(Answer::Rendered(Rendered {
                        text: None,
                        bytes: None,
                        report,
                    }))
                })
            }
            _ => {
                let mut out = Vec::new();
                render(p, false, &mut out, run).map(|r| Answer::Rendered(Rendered::new(out, r)))
            }
        };
        if let (Ok(a), Some(t)) = (&answered, tally.as_mut()) {
            let (Answer::Report(r) | Answer::Rendered(Rendered { report: r, .. })) = a;
            let detailed = p.mode != Mode::Counts && (p.stats || p.mode == Mode::JsonMatches);
            t.close(r, detailed);
        }
        answered.map_err(|message| RpcError {
            code: QUERY_FAILED,
            message,
        })
    }
}

#[derive(Serialize)]
struct Success<'a, T> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: T,
}

#[derive(Serialize)]
struct Failure<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    error: RpcError,
}

fn success<T: Serialize>(id: &Value, result: T) -> String {
    serde_json::to_string(&Success {
        jsonrpc: "2.0",
        id,
        result,
    })
    .unwrap_or_else(|e| {
        failure(
            id,
            QUERY_FAILED,
            format!("error: failed to encode result: {e}"),
        )
    })
}

fn failure(id: &Value, code: i64, message: String) -> String {
    let error = RpcError { code, message };
    // A string and a JSON id always encode.
    serde_json::to_string(&Failure {
        jsonrpc: "2.0",
        id,
        error,
    })
    .unwrap_or_default()
}

/// A request line, read without a tree of its params.
#[derive(Deserialize)]
struct Request<'a> {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    jsonrpc: Value,
    #[serde(default)]
    method: Value,
    #[serde(borrow, default)]
    params: Option<&'a RawValue>,
}

/// Whether a request's params name `terms`.
#[derive(Deserialize)]
struct Terms {
    terms: Option<serde::de::IgnoredAny>,
}

/// `line` as a request, or the response that refuses it.
fn request(line: &str) -> Result<Request<'_>, String> {
    let null = Value::Null;
    let parse_error = |e| failure(&null, PARSE_ERROR, format!("parse error: {e}"));
    let start = line.trim_start();
    let what = if start.starts_with('{') {
        match serde_json::from_str(line) {
            Ok(req) => return Ok(req),
            Err(e) if e.is_data() => format!("invalid request: {e}"),
            Err(e) => return Err(parse_error(e)),
        }
    } else if start.starts_with('[') {
        "batch requests are not supported".to_owned()
    } else {
        "request is not an object".to_owned()
    };
    // A data error, such as a duplicate field, can stop struct decoding
    // before the malformed JSON later on the line.
    serde_json::from_str::<serde::de::IgnoredAny>(line).map_err(parse_error)?;
    Err(failure(&null, INVALID_REQUEST, what))
}

/// One request line to its response line, after any frames on `out`, and
/// whether it asked to shut down.
fn respond(
    session: &Served<'_>,
    tally: &mut Option<Tally>,
    line: &str,
    out: &mut dyn Write,
) -> (String, bool) {
    let req = match request(line) {
        Ok(req) => req,
        Err(refused) => return (refused, false),
    };
    if let Some(t) = tally.as_mut() {
        t.set_request(req.method.as_str(), req.params);
    }
    let id = match &req.id {
        id if id.is_string() || id.is_number() => id,
        _ => {
            let msg = "id must be a string or number (notifications are not supported)";
            return (
                failure(&Value::Null, INVALID_REQUEST, msg.to_owned()),
                false,
            );
        }
    };
    if req.jsonrpc.as_str() != Some("2.0") {
        return (
            failure(id, INVALID_REQUEST, "jsonrpc must be \"2.0\"".to_owned()),
            false,
        );
    }
    let Some(method) = req.method.as_str() else {
        return (
            failure(id, INVALID_REQUEST, "method must be a string".to_owned()),
            false,
        );
    };
    let ran = catch_unwind(AssertUnwindSafe(|| match method {
        #[cfg(test)]
        "panic" => {
            rayon::scope(|s| s.spawn(|_| panic!("boom")));
            unreachable!()
        }
        "query" => {
            let params = req.params.map_or("null", RawValue::get);
            let mut p = match serde_json::from_str::<QueryParams>(params) {
                Ok(p) => p,
                Err(e) => {
                    return (
                        failure(id, INVALID_PARAMS, format!("invalid params: {e}")),
                        false,
                    );
                }
            };
            let refusal = match &p.expr {
                _ if !p.skip.is_empty() && (p.commit.is_none() || !p.stream) => {
                    Some("skip needs commit and stream".to_owned())
                }
                _ if p.rendered && !p.stream => Some("rendered needs stream".to_owned()),
                _ if p.render_corpus.is_some() && !p.rendered_corpus() => {
                    Some("render_corpus needs rendered statistics".to_owned())
                }
                _ if p.skip.len() > MAX_SKIP => Some(format!(
                    "skip lists {} files; the limit is {MAX_SKIP}",
                    p.skip.len()
                )),
                None if params.starts_with('[')
                    || (p.terms.is_empty()
                        && serde_json::from_str::<Terms>(params)
                            .is_ok_and(|t| t.terms.is_none())) =>
                {
                    Some("missing field `terms`".to_owned())
                }
                None => None,
                Some(_) if !p.terms.is_empty() => Some(TERMS_REFUSAL.to_owned()),
                Some(_) if p.regex => Some(REGEX_REFUSAL.to_owned()),
                Some(e) => e.check().err().map(|e| format!("expr: {e}")),
            };
            if let Some(msg) = refusal {
                return (
                    failure(id, INVALID_PARAMS, format!("invalid params: {msg}")),
                    false,
                );
            }
            match session.query(&mut p, out, tally) {
                Ok(answer) => (success(id, answer), false),
                Err(e) => (failure(id, e.code, e.message), false),
            }
        }
        "status" => (success(id, &*session.status), false),
        "shutdown" => (
            success(id, serde_json::json!({ "status": "shutting down" })),
            true,
        ),
        other => (
            failure(id, METHOD_NOT_FOUND, format!("unknown method {other:?}")),
            false,
        ),
    }));
    ran.unwrap_or_else(|payload| {
        if crate::verbose::verbose() {
            fmgrep_index::eprintln_whole!("note: request {id} panicked; the server goes on");
        }
        let msg = format!("error: internal error: {}", panic_message(&*payload));
        (failure(id, INTERNAL_ERROR, msg), false)
    })
}

/// The text a panic carried, as `panic!` gives it.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    match payload.downcast_ref::<&str>() {
        Some(s) => (*s).to_owned(),
        None => match payload.downcast_ref::<String>() {
            Some(s) => s.clone(),
            None => "a panic with no message".to_owned(),
        },
    }
}

/// Answer `input` line by line until EOF (false) or a shutdown (true).
/// `peer` is the client's address, for the log.
fn serve_lines(
    session: &Served<'_>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    peer: Option<SocketAddr>,
) -> Result<bool, String> {
    let mut buf = Vec::new();
    let mut tally = session.log.then(Tally::default);
    loop {
        buf.clear();
        if input
            .read_until(b'\n', &mut buf)
            .map_err(|e| match e.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut => {
                    "closed an idle connection: no request for 5 minutes".to_string()
                }
                _ => format!("error: cannot read request: {e}"),
            })?
            == 0
        {
            return Ok(false);
        }
        let utf8 = std::str::from_utf8(&buf);
        if utf8.as_ref().is_ok_and(|l| l.trim().is_empty()) {
            continue;
        }
        // Nothing of this runs without the flag.
        let started = tally.as_mut().map(|t| {
            *t = Tally::default();
            Started::now()
        });
        let mut counted = Counted {
            out: &mut *out,
            bytes: 0,
            failed: None,
        };
        let (response, shutdown) = match &utf8 {
            Ok(line) => respond(session, &mut tally, line, &mut counted),
            Err(e) => (
                failure(&Value::Null, PARSE_ERROR, format!("parse error: {e}")),
                false,
            ),
        };
        // A write that failed cut the answer: the response would land
        // inside the cut frame, so none is written, and the close is said
        // for what it is.
        let sent = match counted.failed.take() {
            Some(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Err("closed a connection that read none of its answer for 5 minutes".to_string())
            }
            Some(e) => Err(format!("{WRITE_FAILED} matches: {e}")),
            None => counted
                .write_all(format!("{response}\n").as_bytes())
                .and_then(|()| counted.flush())
                .map_err(|e| match e.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => {
                        "closed a connection that read none of its answer for 5 minutes".to_string()
                    }
                    _ => format!("{WRITE_FAILED} response: {e}"),
                }),
        };
        if let (Some(started), Some(tally)) = (&started, tally.as_mut()) {
            let bytes = counted.bytes;
            let failed = sent.as_ref().err().cloned();
            let text = log::line(started, peer, &response, failed, tally, bytes);
            // One write, so lines never mix.
            let _ = std::io::stderr().write_all(text.as_bytes());
        }
        sent?;
        if shutdown {
            return Ok(true);
        }
    }
}

/// Connections answered at once; more wait to be accepted.
const CONNECTIONS: usize = 16;
/// A connection that sends no request, or takes none of its answer, this
/// long is closed.
const IDLE: Duration = Duration::from_secs(300);

/// Serve up to [`CONNECTIONS`] connections at once, each until EOF, until a
/// shutdown. Each answers its requests in order.
fn serve_tcp(session: &Served<'_>, listener: TcpListener) -> Result<(), String> {
    let bound = listener
        .local_addr()
        .map_err(|e| format!("error: cannot accept: {e}"))?;
    // A server bound to every address is reached through loopback.
    let mut wake = bound;
    if wake.ip().is_unspecified() {
        wake.set_ip(match bound {
            SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    let stop = AtomicBool::new(false);
    // Each slot holds the connection its thread answers, for a shutdown.
    let open: Vec<Mutex<Option<TcpStream>>> = (0..CONNECTIONS).map(|_| Mutex::default()).collect();
    let slot = |i: usize| open[i].lock().unwrap_or_else(PoisonError::into_inner);
    std::thread::scope(|s| {
        for i in 0..CONNECTIONS {
            #[cfg(test)]
            let hooks = fmgrep_index::hooks::Hooks::here();
            let (stop, listener, slot) = (&stop, &listener, &slot);
            s.spawn(move || {
                #[cfg(test)]
                hooks.apply();
                while !stop.load(Ordering::Acquire) {
                    let served = listener
                        .accept()
                        .and_then(|(s, peer)| {
                            s.set_nodelay(true)?;
                            s.set_read_timeout(Some(IDLE))?;
                            s.set_write_timeout(Some(IDLE))?;
                            *slot(i) = Some(s.try_clone()?);
                            // A shutdown that swept the slots before this
                            // one was filled has not closed it: do it here.
                            if stop.load(Ordering::Acquire) {
                                s.shutdown(Shutdown::Both)?;
                            }
                            // A frame is small and there is one per matching
                            // file: send them in 64 KiB writes. `serve_lines`
                            // flushes each response.
                            Ok((
                                BufReader::new(s.try_clone()?),
                                BufWriter::with_capacity(64 << 10, s),
                                peer,
                            ))
                        })
                        .map_err(|e| {
                            // Out of descriptors, say: do not spin on it.
                            std::thread::sleep(Duration::from_millis(100));
                            format!("error: cannot accept: {e}")
                        })
                        .and_then(|(mut input, mut output, peer)| {
                            serve_lines(session, &mut input, &mut output, Some(peer))
                        });
                    *slot(i) = None;
                    match served {
                        Ok(true) => {
                            stop.store(true, Ordering::Release);
                            (0..CONNECTIONS)
                                .filter_map(|j| slot(j).take())
                                .for_each(|c| {
                                    let _ = c.shutdown(Shutdown::Both);
                                });
                            // Wake the threads waiting in accept.
                            (0..CONNECTIONS).for_each(|_| drop(TcpStream::connect(wake)));
                        }
                        Ok(false) => {}
                        Err(e) if stop.load(Ordering::Acquire) => drop(e),
                        Err(e) => {
                            fmgrep_index::eprintln_whole!("{e}");
                        }
                    }
                }
            });
        }
    });
    Ok(())
}

/// The tree, or the index dir holding `docs.shard`; else why they are missing.
fn docs_root(req: &ServeRequest<'_>) -> Result<PathBuf, String> {
    let dir = req.index_dir.display();
    if req.manifest.store_docs {
        return match req.index_dir.join(DOCS_SHARD).is_file() {
            true => Ok(req.index_dir.to_path_buf()),
            false => Err(format!("error: {dir} has no {DOCS_SHARD}")),
        };
    }
    let tree = req.manifest.tree(req.corpus_root);
    if !tree.is_dir() {
        return Err(format!("error: {} is not a directory", tree.display()));
    }
    match req.index_dir.join(DOCS_STAMPS).is_file() {
        true => Ok(tree),
        false => Err(format!("error: {dir} has no {DOCS_STAMPS}")),
    }
}

/// `req`'s index and documents; refused when over half the files are gone.
fn hold<'m>(req: &ServeRequest<'m>) -> Result<Served<'m>, String> {
    // A server refuses a damaged path at start, not at a query.
    let files = req.manifest.files.checked()?;
    let root = docs_root(req)?;
    let root = std::fs::canonicalize(&root)
        .map_err(|e| format!("error: cannot resolve {}: {e}", root.display()))?;
    let ask = match req.watch {
        true => Ask::EachQuery,
        false => Ask::Never,
    };
    let mut left_out = Vec::new();
    let loaded = load(
        req.index_dir,
        req.manifest,
        req.corpus_root,
        ask,
        Some(files),
        // A server answers any search: it opens every shard.
        None,
        &mut left_out,
    );
    super::print_diagnostics(left_out);
    let (index, mut docs) = loaded?;
    docs.note_stale(&req.manifest.files);
    if let Some(cause) = docs.refusal() {
        return Err(format!(
            "error: cannot use watchman for {} ({cause}); `fmgrep serve` asks it before each \
             query (pass --no-watch to serve a tree that does not change)",
            root.display()
        ));
    }
    if let Some(why) = docs.mostly_gone(req.manifest.files.len()) {
        return Err(format!("error: {why} under {}", root.display()));
    }
    let mut sampled = Vec::new();
    docs.measure_band(req.manifest, &mut sampled);
    super::print_diagnostics(sampled);
    docs.measure_locate(&index);
    let status = ServeStatus {
        format: Some(req.manifest.format),
        store_docs: req.manifest.store_docs,
        files: req.manifest.num_docs,
        num_bytes: req.manifest.num_bytes,
        index_size_bytes: req.manifest.index_size_bytes,
        load_us: docs.load_wall.as_micros() as u64,
        root: root.display().to_string(),
        commit: req.manifest.commit.clone(),
        why_no_commit: req.manifest.why_no_commit.clone(),
    };
    let status = serde_json::value::to_raw_value(&status)
        .map_err(|e| format!("error: failed to encode the status reply: {e}"))?;
    Ok(Served {
        index,
        docs,
        manifest: req.manifest,
        files,
        index_dir: req.index_dir,
        root,
        status,
        log: req.log,
    })
}

/// Load and check the tree once, then serve; over TCP the bound address
/// printed on `out` is the readiness line.
pub fn run_serve(
    req: &ServeRequest<'_>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<(), String> {
    let session = hold(req)?;
    let listener = match req.listen {
        None => None,
        Some(addr) => {
            let listener = TcpListener::bind(addr)
                .map_err(|e| format!("error: cannot listen on {addr}: {e}"))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("error: cannot listen on {addr}: {e}"))?;
            writeln!(out, "{bound}")
                .and_then(|()| out.flush())
                .map_err(|e| format!("{WRITE_FAILED} readiness line: {e}"))?;
            Some(listener)
        }
    };
    match listener {
        None => serve_lines(&session, input, out, None).map(|_| ()),
        Some(listener) => serve_tcp(&session, listener),
    }
}

/// `status` of a server: `first`, then one `name: value` line per field of
/// its reply, in the reply's order, `none` for a field it leaves out;
/// under `--json` the reply.
pub fn report(out: &mut dyn Write, json: bool, first: &str, s: &ServeStatus) -> Result<(), String> {
    if json {
        let reply = serde_json::to_string(s)
            .map_err(|e| format!("error: failed to encode the status reply: {e}"))?;
        return print::line(out, &reply);
    }
    // No `..`: a new field of the reply does not compile until it prints.
    let ServeStatus {
        format,
        store_docs,
        files,
        num_bytes,
        index_size_bytes,
        load_us,
        root,
        commit,
        why_no_commit,
    } = s;
    let or_none = |v: Option<String>| v.unwrap_or_else(|| "none".to_owned());
    let format = or_none(format.map(|f| f.to_string()));
    let commit = or_none(commit.as_ref().map(|c| format!("{} {}", c.vcs, c.id)));
    let why_no_commit = or_none(why_no_commit.clone());
    let lines = [
        first.to_owned(),
        format!("format: {format}"),
        format!("store_docs: {store_docs}"),
        format!("files: {files}"),
        format!("num_bytes: {num_bytes}"),
        format!("index_size_bytes: {index_size_bytes}"),
        format!("load_us: {load_us}"),
        format!("root: {root}"),
        format!("commit: {commit}"),
        format!("why_no_commit: {why_no_commit}"),
    ];
    lines.iter().try_for_each(|l| print::line(out, l))
}

/// `--shutdown`.
pub fn shutdown(addr: &str) -> Result<Outcome, String> {
    ask::<Value>(addr, "shutdown")?;
    Ok(Outcome::Done)
}

/// One method without params.
fn ask<T: serde::de::DeserializeOwned>(addr: &str, method: &str) -> Result<T, String> {
    ask_on(&mut Conn::open(addr)?, method)
}

fn ask_on<T: serde::de::DeserializeOwned>(conn: &mut Conn, method: &str) -> Result<T, String> {
    let result = conn.call(method, serde_json::json!({}), &mut |_| Ok(()))?;
    conn.decode(result)
}

/// `status`, on a connection that stays open.
pub fn status_on(conn: &mut Conn) -> Result<ServeStatus, String> {
    ask_on(conn, "status")
}

/// `p` (with `stream` and `rendered`) answered by the server: its output
/// copied to `out` as it comes, as a local search prints it, then the
/// report, over the client's `part` when it searched files that matched
/// nothing. The search fails as a local one does when it searched no file.
/// The first frame, or the result, prints what `held` holds: the server
/// took the query.
pub fn rendered(
    conn: &mut Conn,
    p: &QueryParams,
    part: Option<&Part>,
    json: bool,
    out: &mut dyn Write,
    held: &mut super::HeldDiagnostics,
) -> Result<OutputReport, String> {
    let sent =
        serde_json::to_value(p).map_err(|e| format!("error: failed to encode request: {e}"))?;
    // The report alone is printed by this client under `--json`.
    let printed = p.mode != Mode::Counts && (!json || p.mode == Mode::JsonMatches);
    let mut pipe = Pipe::new(&mut *out);
    let result = conn.call("query", sent, &mut |frame| {
        held.print();
        match printed {
            true => pipe.raw(frame),
            false => Ok(()),
        }
    })?;
    held.print();
    pipe.finish()?;
    let report = match p.mode {
        Mode::Counts => conn.decode(result)?,
        _ => conn.decode::<Rendered>(result)?.report,
    };
    let report = match part {
        Some(part) => merge::report(report, &part.report),
        None => report,
    };
    let report = super::searched(report, p)?;
    match printed {
        true => Ok(report),
        false => render(p, json, out, |_| Ok(report)),
    }
}

/// `p` (with `stream`) answered by the server: each event to `sink`, then
/// the report. The first frame, or the result, prints what `held` holds:
/// the server took the query.
pub fn remote(
    conn: &mut Conn,
    p: &QueryParams,
    sink: &mut dyn MatchSink,
    held: &mut super::HeldDiagnostics,
) -> Result<OutputReport, String> {
    let sent =
        serde_json::to_value(p).map_err(|e| format!("error: failed to encode request: {e}"))?;
    let result = conn.call("query", sent, &mut |frame| {
        held.print();
        Frame::decode(frame)?.replay(sink)
    })?;
    held.print();
    match p.mode {
        Mode::Counts => conn.decode(result),
        _ => Ok(conn.decode::<Rendered>(result)?.report),
    }
}

#[cfg(test)]
mod tests;
