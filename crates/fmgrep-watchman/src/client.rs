//! One connection to the daemon for a whole search: opened without a
//! thread, kept for the calls that follow, and read under the search's
//! deadline.
//!
//! A process that writes to a socket its peer closed gets `EPIPE` and
//! not a signal: Rust ignores `SIGPIPE` at start and fmgrep never restores
//! it. A caller that does must expect the signal here.

use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::mem;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

/// The longest reply read; a reply is one line of JSON.
pub(crate) const MAX_REPLY: usize = 64 << 20;

/// Reads that fail once the deadline passes.
struct Until(UnixStream, Instant);

impl Read for Until {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // macOS refuses (EINVAL) once the peer closed; the read then returns.
        let _ = self.0.set_read_timeout(Some(left));
        self.0.read(buf)
    }
}

pub(crate) struct Conn(BufReader<Until>);

/// Why a call has no reply; `closed` when the peer had closed the
/// connection before it sent anything, as a daemon that restarted has.
pub(crate) struct Fail {
    pub closed: bool,
    pub text: String,
}

/// Connects to `sock` before `deadline`: without a thread, the socket
/// non-blocking and polled for the connect.
fn connect(sock: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let path = sock.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    if path.len() >= addr.sun_path.len() || path.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path too long"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in addr.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    // SAFETY: the descriptor is new and owned by the stream from here on.
    let stream = unsafe {
        // Where the system allows, the flag is set by `socket` itself, so that
        // no fork+exec of another thread can pass the descriptor on.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let kind = libc::SOCK_STREAM;
        let fd = libc::socket(libc::AF_UNIX, kind, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = UnixStream::from_raw_fd(fd);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        stream
    };
    stream.set_nonblocking(true)?;
    let fd = stream.as_raw_fd();
    loop {
        // SAFETY: `addr` is a sockaddr_un and the length says so.
        let done = unsafe {
            libc::connect(
                fd,
                (&raw const addr).cast(),
                mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if done == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => {}
            // A full backlog: the daemon is busy, so wait a little.
            Some(libc::EAGAIN) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(libc::EAGAIN) => return Err(io::ErrorKind::TimedOut.into()),
            Some(libc::EINPROGRESS | libc::EALREADY) => {
                writable(fd, deadline)?;
                if let Some(e) = stream.take_error()? {
                    return Err(e);
                }
                break;
            }
            Some(libc::EISCONN) => break,
            _ => return Err(err),
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Waits until `fd` can be written, or `deadline`.
fn writable(fd: i32, deadline: Instant) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let ms = i32::try_from(left.as_nanos().div_ceil(1_000_000).max(1)).unwrap_or(i32::MAX);
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd, and the count says so.
        match unsafe { libc::poll(&raw mut p, 1, ms) } {
            1.. => return Ok(()),
            0 if Instant::now() >= deadline => return Err(io::ErrorKind::TimedOut.into()),
            0 => {}
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return Err(io::Error::last_os_error()),
        }
    }
}

impl Conn {
    /// A connection to `sock`, to be read before `deadline`. Why not, as
    /// a search says it: no daemon on the socket, or too late.
    pub fn open(sock: &Path, deadline: Instant) -> Result<Self, String> {
        let stream = connect(sock, deadline).map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut => "watchman: timed out".to_owned(),
            _ => format!("no watchman daemon answers on {} ({e})", sock.display()),
        })?;
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = stream.set_write_timeout(Some(left.max(Duration::from_millis(1))));
        Ok(Self(BufReader::new(Until(stream, deadline))))
    }

    /// The reply to `command`, or the error in it. Unilateral PDUs and log
    /// lines are skipped.
    pub fn call(&mut self, command: &Value) -> Result<Result<Value, String>, Fail> {
        let fail = |e: &dyn std::fmt::Display, closed| Fail {
            closed,
            text: e.to_string(),
        };
        let gone = |e: &io::Error| {
            matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            )
        };
        // One write: watchman misreads a PDU whose first read is short.
        let sent = (&self.0.get_ref().0).write_all(format!("{command}\n").as_bytes());
        sent.map_err(|e| fail(&e, gone(&e)))?;
        let mut heard = false;
        loop {
            let mut line = Vec::new();
            let mut limited = (&mut self.0).take(MAX_REPLY as u64 + 1);
            let n = limited
                .read_until(b'\n', &mut line)
                .map_err(|e| fail(&e, !heard && gone(&e)))?;
            if n == 0 {
                return Err(fail(&"no reply", !heard));
            }
            if line.len() > MAX_REPLY {
                return Err(fail(&"a reply larger than 64 MiB", false));
            }
            heard = true;
            let reply: Value = serde_json::from_slice(&line).map_err(|e| fail(&e, false))?;
            let unilateral = reply.get("unilateral").and_then(Value::as_bool) == Some(true);
            if unilateral || reply.get("log").is_some() {
                continue;
            }
            return Ok(match reply.get("error") {
                Some(e) => Err(e.as_str().unwrap_or("an error").to_owned()),
                None => Ok(reply),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_deadline_fails_at_once_in_writable_and_call() {
        let (a, _b) = UnixStream::pair().unwrap();
        let past = Instant::now() - Duration::from_millis(1);
        let err = writable(a.as_raw_fd(), past).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        let mut conn = Conn(BufReader::new(Until(a, past)));
        let err = conn.call(&serde_json::json!(["watch-list"])).unwrap_err();
        assert!(!err.closed);
    }
}
