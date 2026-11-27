//! Which hosts a witness file may name: the ones the user trusts.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::locate::Witness;

/// An entry of the trust file, or the address of a witness. The host is
/// lowercased and has no brackets.
#[derive(Debug, PartialEq)]
pub(super) struct Entry {
    pub(super) host: String,
    pub(super) port: Option<u16>,
}

/// Non-empty, non-comment trimmed lines with 1-based line numbers, BOM stripped.
pub(super) fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .enumerate()
        .map(|(n, line)| (n + 1, line.trim()))
        .filter(|(_, v)| !v.is_empty() && !v.starts_with('#'))
}

/// $XDG_CONFIG_HOME/fmgrep/trusted-hosts, else $HOME/.config/fmgrep/trusted-hosts.
/// A relative value is ignored, as for the cache. Without either, only
/// loopback is trusted. It never depends on the cwd or the repository.
fn file() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let xdg = var("XDG_CONFIG_HOME").filter(|p| p.is_absolute());
    let home = var("HOME").filter(|p| p.is_absolute());
    let dir = xdg.or_else(|| home.map(|h| h.join(".config")))?;
    Some(dir.join("fmgrep").join("trusted-hosts"))
}

/// HOST, HOST:PORT, [V6] or [V6]:PORT.
pub(super) fn entry(s: &str) -> Option<Entry> {
    if s.is_empty()
        || s.starts_with('#')
        || s.contains(|c: char| c == '/' || c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let parse_port = |p: &str| -> Option<u16> {
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse::<u16>().ok().filter(|&n| n > 0))
            .flatten()
    };
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(parse_port(after.strip_prefix(':')?)?),
        };
        (host, port)
    } else if s.matches(':').count() == 1 {
        let (host, port) = s.split_once(':')?;
        (host, Some(parse_port(port)?))
    } else {
        if s.contains(':') && s.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        // A name, or an IPv6 address without brackets: a host alone.
        (s, None)
    };
    (!host.is_empty() && !host.contains(['[', ']'])).then(|| Entry {
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// One entry a line; blank lines and lines that start with # are skipped.
fn parse(text: &str, shown: &Path) -> Result<Vec<Entry>, String> {
    lines(text)
        .map(|(n, v)| {
            entry(v).ok_or_else(|| {
                format!(
                    "error: {}:{n}: {v} is not HOST or HOST:PORT",
                    shown.display()
                )
            })
        })
        .collect()
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// Whether an entry has the host of the address, and its port unless the
/// entry has none.
fn listed(entries: &[Entry], addr: &Entry) -> bool {
    entries
        .iter()
        .any(|e| e.host == addr.host && (e.port.is_none() || e.port == addr.port))
}

fn covers(entries: &[Entry], addr: &Entry) -> bool {
    is_loopback(&addr.host) || listed(entries, addr)
}

fn read(path: &Path) -> Result<Vec<Entry>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text, path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("error: cannot read {}: {e}", path.display())),
    }
}

/// The trust command for an address, quoted for a shell.
fn command(addr: &str) -> String {
    if addr
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        format!("fmgrep trust {addr}")
    } else {
        let quoted = addr.replace('\'', "'\\''");
        format!("fmgrep trust '{quoted}'")
    }
}

/// A witness is honoured only for a trusted host. Loopback needs no file.
pub fn check(w: &Witness) -> Result<(), String> {
    let Some(addr) = entry(&w.addr) else {
        return Err(format!(
            "error: {}: {} is not HOST:PORT",
            w.file.display(),
            w.addr
        ));
    };
    if is_loopback(&addr.host) {
        return Ok(());
    }
    let entries = file().map(|f| read(&f)).transpose()?.unwrap_or_default();
    if covers(&entries, &addr) {
        return Ok(());
    }
    Err(format!(
        "error: {} names the server at {}, and {} is not a trusted host; to trust it, run: {}",
        w.file.display(),
        w.addr,
        addr.host,
        command(&w.addr)
    ))
}

/// fmgrep trust ARG: append ARG to the trust file unless it is listed.
pub fn add(arg: &str) -> Result<String, String> {
    let path = file().ok_or("error: no config directory: set XDG_CONFIG_HOME or HOME")?;
    add_to(&path, arg)
}

fn add_to(path: &Path, arg: &str) -> Result<String, String> {
    let new = entry(arg).ok_or_else(|| format!("error: {arg} is not HOST or HOST:PORT"))?;
    let shown = path.display();
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("error: cannot read {shown}: {e}")),
    };
    if listed(&parse(&old, path)?, &new) {
        return Ok(format!("{arg} is already trusted ({shown})"));
    }
    let fail = |e: std::io::Error| format!("error: cannot write {shown}: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let gap = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(fail)?;
    // One write, so that concurrent runs never merge two entries into a line.
    let line = format!("{gap}{}\n", arg.to_ascii_lowercase());
    f.write_all(line.as_bytes()).map_err(fail)?;
    Ok(format!("trusted {arg}: added to {shown}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> Entry {
        entry(s).unwrap()
    }

    fn trusts(text: &str, a: &str) -> bool {
        covers(&parse(text, Path::new("t")).unwrap(), &addr(a))
    }

    #[test]
    fn host_and_port_are_matched_exactly() {
        assert!(trusts("h\n", "H:1"));
        assert!(trusts("H\n", "h:9"));
        assert!(trusts("h:1\n", "h:1"));
        assert!(!trusts("h:1\n", "h:2"));
        assert!(!trusts("h\n", "h2:1"));
        assert!(!trusts("h.example\n", "example:1"));
        assert!(!trusts("", "h:1"));
    }

    #[test]
    fn comments_blanks_crlf_and_bom_are_skipped() {
        let text = "\u{feff}# mine\r\n\r\n  h:1  \r\n# h:2\r\n";
        assert_eq!(parse(text, Path::new("t")).unwrap(), vec![addr("h:1")]);
    }

    #[test]
    fn ipv6_is_written_in_brackets() {
        assert!(trusts("[fe80::1]\n", "[FE80::1]:7"));
        assert!(trusts("[fe80::1]:7\n", "[fe80::1]:7"));
        assert!(!trusts("[fe80::1]:7\n", "[fe80::1]:8"));
        assert_eq!(addr("fe80::1").port, None);
        assert!(entry("[fe80::1").is_none());
        assert!(entry("[fe80::1]x").is_none());
    }

    #[test]
    fn a_bad_line_is_an_error_with_its_line() {
        let e = parse("a\nb:x\n", Path::new("t")).unwrap_err();
        assert_eq!(e, "error: t:2: b:x is not HOST or HOST:PORT");
        assert!(parse("a/b\n", Path::new("t")).is_err());
        assert!(parse(":1\n", Path::new("t")).is_err());
        assert!(parse("a:70000\n", Path::new("t")).is_err());
        for bad in [
            "h:0", "h:+7", "[::1]:0", "[::1]:+7", "a:b:c", "[a[b]:7", "a]b:7", "a[b", "\x1bh:7",
            "h\x00:7", "h\x7f:7",
        ] {
            assert!(entry(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn command_quotes_shell_metacharacters() {
        assert_eq!(
            command("server.example:7777"),
            "fmgrep trust server.example:7777"
        );
        assert_eq!(
            command("\u{ff28}.example:7777"),
            "fmgrep trust \u{ff28}.example:7777"
        );
        assert_eq!(command("[fe80::1]:7777"), "fmgrep trust '[fe80::1]:7777'");
        assert_eq!(command("x$(id):7777"), "fmgrep trust 'x$(id):7777'");
        assert_eq!(command("x;rm:7777"), "fmgrep trust 'x;rm:7777'");
        assert_eq!(command("x'y:7777"), "fmgrep trust 'x'\\''y:7777'");
        assert_eq!(
            command("x['$(id)]:7777"),
            "fmgrep trust 'x['\\''$(id)]:7777'"
        );
    }

    #[test]
    fn loopback_is_always_trusted() {
        for a in ["LOCALHOST:9", "[::1]:9", "127.0.0.1:9"] {
            assert!(trusts("", a), "{a}");
        }
        for a in ["127.0.0.2:9", "localhost.example:9"] {
            assert!(!trusts("", a), "{a}");
        }
    }

    #[test]
    fn concurrent_adds_write_one_well_formed_line_each() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("trusted-hosts");
        let gate = std::sync::Barrier::new(48);
        std::thread::scope(|s| {
            for n in 0..48 {
                let (path, gate) = (&path, &gate);
                s.spawn(move || {
                    gate.wait();
                    add_to(path, &format!("h{n}:{}", 1000 + n)).unwrap();
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(parse(&text, &path).unwrap().len(), 48, "{text}");
    }

    #[test]
    fn add_creates_appends_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cfg/fmgrep/trusted-hosts");
        let said = add_to(&path, "Host.Example:7").unwrap();
        assert!(
            said.starts_with("trusted Host.Example:7: added to "),
            "{said}"
        );
        assert!(
            add_to(&path, "host.example:7")
                .unwrap()
                .contains("already trusted")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "host.example:7\n");
        std::fs::write(&path, "# mine\nold").unwrap();
        add_to(&path, "[::2]").unwrap();
        add_to(&path, "old:1").unwrap();
        assert!(add_to(&path, "[::2]:5").unwrap().contains("already"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\nold\n[::2]\n"
        );
        assert!(add_to(&path, "a/b").is_err());
        assert!(add_to(&path, "#x").is_err());
        assert_eq!(addr("\u{ff28}.example").host, "\u{ff28}.example");
    }
}
