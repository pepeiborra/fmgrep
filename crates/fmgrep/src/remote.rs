//! The JSON-RPC client connection.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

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

/// How long a connect to one address of a server may take: a server that
/// drops packets would otherwise cost the system's timeout, about 75 s on
/// macOS.
const CONNECT: Duration = Duration::from_secs(3);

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
        let stream = connect_to(addr.to_socket_addrs()?, CONNECT)?;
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

/// The first of `addrs` that accepts within `limit`, or the last error.
fn connect_to(
    addrs: impl Iterator<Item = SocketAddr>,
    limit: Duration,
) -> std::io::Result<TcpStream> {
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, limit) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "the name has no address")
    }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    #[cfg(unix)]
    use std::time::Instant;

    /// A listener whose queue of pending connections is full: a connect to
    /// it gets no answer, as to a host that drops packets.
    #[cfg(unix)]
    fn full_listener() -> (TcpListener, SocketAddr, Vec<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        {
            use std::os::fd::AsRawFd;
            // SAFETY: `listen` on a socket that this test owns.
            assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 1) }, 0);
        }
        let mut held = Vec::new();
        for _ in 0..8 {
            let probe = Duration::from_millis(100);
            match TcpStream::connect_timeout(&addr, probe) {
                Ok(s) => held.push(s),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return (l, addr, held),
                Err(e) => panic!("{e}"),
            }
        }
        panic!("the queue of the listener never filled");
    }

    #[cfg(unix)]
    fn closed_port() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    }

    const LIMIT: Duration = Duration::from_millis(200);

    #[cfg(unix)]
    #[test]
    fn a_full_listener_times_out() {
        let (_l, addr, _held) = full_listener();
        let t = Instant::now();
        let e = connect_to([addr].into_iter(), LIMIT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn every_address_is_tried() {
        let (_l, full, _held) = full_listener();
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let addrs = [full, live.local_addr().unwrap()];
        connect_to(addrs.into_iter(), LIMIT).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_last_error_is_returned() {
        let (_l, full, _held) = full_listener();
        let e = connect_to([closed_port(), full].into_iter(), LIMIT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn connect_gives_up_after_its_limit() {
        let (_l, addr, _held) = full_listener();
        let t = Instant::now();
        let Err(e) = Conn::connect(&addr.to_string()) else {
            panic!("connected to a full listener");
        };
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
        assert!(t.elapsed() < CONNECT + Duration::from_secs(2));
    }

    #[test]
    fn no_address_is_an_error() {
        let e = connect_to(std::iter::empty(), LIMIT).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    }
}
