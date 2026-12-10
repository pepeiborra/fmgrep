//! `serve --log-queries`: one JSON line on stderr for each request answered.

use std::io::Write;
use std::net::SocketAddr;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::remote::RpcError;
use crate::sink::{DocMatches, MatchSink};
use crate::wire::{OutputReport, QueryReport};

/// The numbers of one answered query. Each is absent when this query has
/// no such number.
#[derive(Default, Serialize)]
pub struct Tally {
    #[serde(skip)]
    pub method: Option<String>,
    #[serde(skip)]
    pub query: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_searched: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_searched: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_with_matches: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_lines: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_us: Option<u64>,
}

impl Tally {
    /// Capture the method and the query params as the request gave them.
    pub fn set_request(&mut self, method: Option<&str>, params: Option<&RawValue>) {
        self.method = method.map(str::to_owned);
        if self.method.as_deref() == Some("query") {
            self.query = params
                .and_then(|p| serde_json::from_str(p.get()).ok())
                .map(asked);
        }
    }

    /// Settle the numbers of an answered query from its report. `detailed`:
    /// the sink was fed rg's statistics (`stats`, or JSON matches), so its
    /// matches, matched lines and corpus count, the corpus being the files
    /// the search keeps. Else rg's statistics were never computed, and
    /// `matches` comes from the report.
    pub fn close(&mut self, report: &OutputReport, detailed: bool) {
        let queries = report.queries.iter();
        self.search_us = Some(queries.clone().map(|q: &QueryReport| q.latency_us).sum());
        self.files_with_matches = Some(queries.clone().map(|q| q.docs_matched as u64).sum());
        match detailed {
            true => {
                self.matches.get_or_insert(0);
                self.matched_lines.get_or_insert(0);
            }
            false => {
                self.matches = Some(queries.map(|q| q.total_matches).sum());
                (self.matched_lines, self.files_searched, self.bytes_searched) = (None, None, None);
            }
        }
    }
}

/// A sink that adds up what passes through it, for the log.
pub struct Tallied<'a> {
    pub inner: &'a mut dyn MatchSink,
    pub tally: &'a mut Tally,
}

impl MatchSink for Tallied<'_> {
    fn corpus(&mut self, docs: usize, bytes: u64) -> Result<(), String> {
        (self.tally.files_searched, self.tally.bytes_searched) = (Some(docs as u64), Some(bytes));
        self.inner.corpus(docs, bytes)
    }

    fn term_start(&mut self, term: &str) -> Result<(), String> {
        self.inner.term_start(term)
    }

    fn doc(&mut self, m: DocMatches<'_>) -> Result<(), String> {
        *self.tally.matches.get_or_insert(0) += m.stats.matches();
        *self.tally.matched_lines.get_or_insert(0) += m.stats.matched_lines();
        self.inner.doc(m)
    }

    fn term_end(&mut self, report: &QueryReport) -> Result<(), String> {
        self.inner.term_end(report)
    }
}

/// A writer that counts the bytes it passes on.
pub struct Counted<'a> {
    pub out: &'a mut dyn Write,
    pub bytes: u64,
    /// The first error of a write or flush: the answer is cut, and what
    /// follows would be written into the cut frame.
    pub failed: Option<std::io::Error>,
}

impl Write for Counted<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(b).inspect_err(|e| self.note(e))?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush().inspect_err(|e| self.note(e))
    }
}

impl Counted<'_> {
    fn note(&mut self, e: &std::io::Error) {
        // `write_all` retries an interrupted write by itself.
        if self.failed.is_none() && e.kind() != std::io::ErrorKind::Interrupted {
            self.failed = Some(std::io::Error::new(e.kind(), e.to_string()));
        }
    }
}

/// When a request was read.
pub struct Started {
    at: SystemTime,
    clock: Instant,
}

impl Started {
    pub fn now() -> Self {
        Self {
            at: SystemTime::now(),
            clock: Instant::now(),
        }
    }
}

#[derive(Serialize)]
struct Failed {
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<i64>,
    message: String,
}

#[derive(Serialize)]
struct Line {
    ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<Value>,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failed>,
    #[serde(flatten)]
    tally: Tally,
    bytes_sent: u64,
    total_us: u64,
}

/// A response line's error, when it is one.
#[derive(Deserialize)]
struct Peek {
    error: Option<RpcError>,
}

/// `params` as the client sent them, with the skip list a count.
fn asked(mut params: Value) -> Value {
    if let Some(Value::Array(a)) = params.get_mut("skip") {
        let len = a.len();
        *params.get_mut("skip").unwrap() = Value::from(len);
    }
    params
}

/// The line of one request: the `response` line and any write failure.
pub fn line(
    started: &Started,
    peer: Option<SocketAddr>,
    response: &str,
    write_failed: Option<String>,
    tally: &mut Tally,
    bytes_sent: u64,
) -> String {
    let total_us = started.clock.elapsed().as_micros() as u64;
    let method = tally.method.take();
    let query = tally.query.take();
    // Successful queries always populate `search_us` and need no response parse.
    let refused = (tally.search_us.is_none())
        .then(|| serde_json::from_str::<Peek>(response).ok()?.error)
        .flatten();
    let error = match (write_failed, refused) {
        (Some(message), _) => Some((None, message)),
        (None, Some(e)) => Some((Some(e.code), e.message)),
        (None, None) => None,
    };
    if error.is_some() {
        *tally = Tally::default();
    }
    let entry = Line {
        ts: rfc3339_ms(started.at),
        peer: peer.map(|p| p.to_string()),
        method,
        query,
        outcome: if error.is_some() { "error" } else { "ok" },
        error: error.map(|(code, message)| Failed { code, message }),
        tally: std::mem::take(tally),
        bytes_sent,
        total_us,
    };
    let mut text = serde_json::to_string(&entry).unwrap_or_default();
    text.push('\n');
    text
}

/// UTC, to the millisecond: `2026-11-27T09:30:15.042Z`.
fn rfc3339_ms(t: SystemTime) -> String {
    let ms = t
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let (days, rest) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Days since 1970-01-01 to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s, milli) = (
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000,
    );
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(secs: u64, ms: u64) -> String {
        rfc3339_ms(UNIX_EPOCH + Duration::from_millis(secs * 1000 + ms))
    }

    #[test]
    fn a_query_is_logged_with_its_params_and_a_status_without() {
        let raw = |s: &str| RawValue::from_string(s.to_owned()).unwrap();
        let mut t = Tally::default();
        t.set_request(Some("query"), Some(&raw(r#"{"terms":["x"],"regex":true}"#)));
        assert_eq!(t.query.as_ref().unwrap()["terms"], serde_json::json!(["x"]));
        let mut t = Tally::default();
        t.set_request(Some("status"), Some(&raw(r#"{"terms":["x"]}"#)));
        assert_eq!((t.method.as_deref(), t.query), (Some("status"), None));
    }

    #[test]
    fn dates() {
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(1_709_209_815, 42), "2024-02-29T12:30:15.042Z");
        assert_eq!(at(1_796_117_415, 999), "2026-12-01T09:30:15.999Z");
    }
}
