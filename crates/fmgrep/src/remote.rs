//! The JSON-RPC client connection.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize)]
pub struct Request<'a, P> {
    pub jsonrpc: &'static str,
    pub id: u64,
    pub method: &'a str,
    pub params: P,
}

#[derive(Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

/// One connection, one request in flight; every `Err` of a call is
/// printable.
pub struct Conn {
    addr: String,
    stream: BufReader<TcpStream>,
    /// The code of the last error response.
    code: Option<i64>,
}

impl Conn {
    /// A connection to `addr`, or why the server cannot be reached.
    pub fn connect(addr: &str) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            addr: addr.to_owned(),
            stream: BufReader::with_capacity(64 << 10, stream),
            code: None,
        })
    }

    /// The JSON-RPC code of the error that the last call got back, if the
    /// server answered it with one.
    pub fn code(&self) -> Option<i64> {
        self.code
    }

    /// [`Self::connect`], with a printable error.
    pub fn open(addr: &str) -> Result<Self, String> {
        Self::connect(addr).map_err(|e| format!("error: cannot reach the server at {addr}: {e}"))
    }

    /// Each frame goes whole to `body` until the response line, whose
    /// `result` this is.
    pub fn call(
        &mut self,
        method: &str,
        params: Value,
        body: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<Value, String> {
        self.code = None;
        let addr = &self.addr;
        let io = |e: std::io::Error| format!("error: {addr}: {e}");
        let request = Request {
            jsonrpc: "2.0",
            id: 1,
            method,
            params,
        };
        let request = serde_json::to_string(&request)
            .map_err(|e| format!("error: failed to encode request: {e}"))?;
        let stream = self.stream.get_mut();
        stream
            .write_all(format!("{request}\n").as_bytes())
            .map_err(io)?;
        let (mut line, mut frame) = (String::new(), Vec::new());
        loop {
            line.clear();
            self.stream.read_line(&mut line).map_err(io)?;
            if !line.starts_with(|c: char| c.is_ascii_digit()) {
                break;
            }
            let len: u64 = line
                .trim_end()
                .parse()
                .map_err(|e| format!("error: {addr}: bad frame header: {e}"))?;
            frame.clear();
            // The frame grows as its bytes come: the server's length
            // allocates nothing.
            let got = (&mut self.stream)
                .take(len)
                .read_to_end(&mut frame)
                .map_err(io)?;
            if got as u64 != len {
                return Err(format!("error: {addr}: connection closed mid-frame"));
            }
            body(&frame)?;
        }
        if line.is_empty() {
            return Err(format!(
                "error: {addr}: connection closed without a response"
            ));
        }
        let mut response: Value = serde_json::from_str(&line)
            .map_err(|e| format!("error: {addr}: unparsable response: {e}"))?;
        if let Some(err) = response.get_mut("error") {
            let e: RpcError = serde_json::from_value(err.take())
                .map_err(|e| format!("error: {addr}: unparsable error: {e}"))?;
            self.code = Some(e.code);
            let message = e.message.strip_prefix("error: ").unwrap_or(&e.message);
            return Err(format!("error: server: {message}"));
        }
        Ok(response
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    pub fn decode<T: serde::de::DeserializeOwned>(&self, result: Value) -> Result<T, String> {
        serde_json::from_value(result)
            .map_err(|e| format!("error: {}: unexpected result: {e}", self.addr))
    }
}

/// Where a server's address came from.
pub enum Source {
    Flag,
    /// `FMGREP_SERVER`.
    Env,
    /// A witness file.
    Witness(std::path::PathBuf),
}

/// A server's address, and where it came from.
pub struct Server {
    pub addr: String,
    pub from: Source,
}

impl std::fmt::Display for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server at {}", self.addr)?;
        match &self.from {
            Source::Flag => Ok(()),
            Source::Env => write!(f, " (FMGREP_SERVER)"),
            Source::Witness(file) => write!(f, " (witness {})", file.display()),
        }
    }
}
