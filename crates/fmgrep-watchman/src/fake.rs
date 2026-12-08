//! A watchman daemon that a test scripts, on a socket in a directory the
//! test owns. Each connection takes any number of commands, one JSON array
//! a line; before each reply the daemon sends a unilateral PDU, as a real
//! one does, which a client must skip. It records the commands it got and
//! the connections it accepted.
//!
//! ```
//! use fmgrep_watchman::{Token, Watchman, fake::Fake};
//! use serde_json::json;
//! use std::time::Duration;
//!
//! let dir = std::env::temp_dir().join(format!("fake-doc-{}", std::process::id()));
//! std::fs::create_dir_all(&dir).unwrap();
//! let fake = Fake::start(&dir, |cmd| match cmd[0].as_str() {
//!     Some("clock") => json!({"clock": "c:1:2:3:4"}),
//!     _ => json!({"error": "unexpected"}),
//! });
//! let w = Watchman::at(fake.sock().to_owned(), Duration::from_secs(5));
//! assert!(w.mark(std::path::Path::new("/w")).is_err());
//! assert_eq!(fake.sent(), ["watch-list"]);
//! # std::fs::remove_dir_all(dir).unwrap();
//! ```

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

/// A daemon that answers every command with what `reply` makes of it.
pub struct Fake {
    sock: PathBuf,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    commands: Vec<Value>,
    read: usize,
    accepts: usize,
}

impl Fake {
    /// Listens on `dir/sock`; the daemon lives as long as the process.
    pub fn start(dir: &Path, reply: impl Fn(&Value) -> Value + Send + Sync + 'static) -> Self {
        let sock = dir.join("sock");
        let listener = UnixListener::bind(&sock).expect("a socket for the fake daemon");
        let (seen, reply) = (Arc::new(Mutex::new(Seen::default())), Arc::new(reply));
        let theirs = Arc::clone(&seen);
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                theirs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .accepts += 1;
                let (seen, reply) = (Arc::clone(&theirs), Arc::clone(&reply));
                std::thread::spawn(move || serve(conn, &seen, &*reply));
            }
        });
        Self { sock, seen }
    }

    pub fn sock(&self) -> &Path {
        &self.sock
    }

    /// The names of the commands received since the last call.
    pub fn sent(&self) -> Vec<String> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let names = seen.commands[seen.read..]
            .iter()
            .map(|c| c[0].as_str().unwrap_or("").to_owned())
            .collect();
        seen.read = seen.commands.len();
        names
    }

    /// Every command received, whole.
    pub fn commands(&self) -> Vec<Value> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.commands.clone()
    }

    /// The connections accepted so far.
    pub fn accepts(&self) -> usize {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accepts
    }
}

fn serve(conn: UnixStream, seen: &Mutex<Seen>, reply: &dyn Fn(&Value) -> Value) {
    let mut out = &conn;
    for line in BufReader::new(&conn).lines().map_while(Result::ok) {
        let Ok(command) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .commands
            .push(command.clone());
        let noise = json!({"unilateral": true, "log": "noise"});
        if writeln!(out, "{noise}\n{}", reply(&command)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;

    use serde_json::json;

    use super::Fake;

    #[test]
    fn one_connection_takes_many_commands_and_sends_noise_first() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::start(dir.path(), |cmd| json!({"echo": cmd[0]}));
        let mut conn = UnixStream::connect(fake.sock()).unwrap();
        let mut lines = BufReader::new(conn.try_clone().unwrap()).lines();
        for name in ["clock", "query"] {
            writeln!(conn, "{}", json!([name, "/w"])).unwrap();
            let noise: serde_json::Value =
                serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(noise["unilateral"], true);
            let reply: serde_json::Value =
                serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(reply, json!({"echo": name}));
        }
        assert_eq!(
            (fake.sent(), fake.accepts()),
            (["clock", "query"].map(String::from).to_vec(), 1)
        );
        assert!(fake.sent().is_empty(), "sent drains");
        UnixStream::connect(fake.sock()).unwrap();
        while fake.accepts() < 2 {
            std::thread::yield_now();
        }
    }
}
