//! Errors that mean more than "this call failed": watchman is poisoned, or
//! out of a resource (open files, inotify instances or watches). Each gets
//! one line that says what watchman said and what to do about it.
//!
//! An error is matched on watchman's own wording, at the end of a line where
//! that is how it ends, and not on words anywhere in the message: a path
//! may hold any word, as in `unable to resolve root /w/inotify/poisoned/c`.

/// `line` without its "watchman: " prefix, at most 200 characters.
fn cut(line: &str) -> String {
    let line = line.trim();
    let line = line.strip_prefix("watchman: ").unwrap_or(line);
    match line.char_indices().nth(200) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line.to_owned(),
    }
}

/// The first line of what watchman said.
fn brief(why: &str) -> String {
    cut(why.lines().next().unwrap_or_default())
}

/// What a poisoned watchman says triggered it: the rest of the line that
/// says "triggering condition", or the line after it.
fn condition(why: &str) -> Option<String> {
    let mut lines = why.lines();
    let line = lines.find(|l| l.to_lowercase().contains("triggering condition"))?;
    let (_, tail) = line.split_once(':').unwrap_or_default();
    let tail = Some(tail).filter(|t| !t.trim().is_empty());
    tail.or_else(|| lines.find(|l| !l.trim().is_empty()))
        .map(cut)
}

/// Whether a line of `l` (lower case) ends with `p`, a full stop aside.
fn ends_line(l: &str, p: &str) -> bool {
    l.lines()
        .any(|line| line.trim_end().trim_end_matches('.').ends_with(p))
}

/// Whether `why` is watchman's own header of a poisoned daemon, "A
/// non-recoverable condition has triggered", as the first line: a path in
/// another error may hold those words.
pub fn poisoned(why: &str) -> bool {
    let first = why.lines().next().unwrap_or_default().to_lowercase();
    let first = first.trim();
    let first = first.strip_prefix("watchman: ").unwrap_or(first);
    first.starts_with("a non-recoverable condition has triggered")
}

/// Whether `why` says that watchman is poisoned or out of open files of
/// its own: nothing more can be asked of it. A limit of inotify instances
/// or watches refuses the one watch asked for, not the daemon.
pub fn lasting(why: &str) -> bool {
    poisoned(why) || ends_line(&why.to_lowercase(), "too many open files")
}

/// If `why` is watchman's own error for a poison or a resource limit, one
/// line: what it said and what to do.
pub fn explain(why: &str) -> Option<String> {
    let l = why.to_lowercase();
    let poisoned = poisoned(why);
    if l.contains("is not watched") && !poisoned {
        return None;
    }
    let has = |p: &str| l.contains(p);
    let ends = |p: &str| ends_line(&l, p);
    let files = ends("too many open files");
    let open_files = "watchman ran out of open files: raise its limit \
                      (`ulimit -n`, or `maxfiles` in launchd on macOS)";
    let hint = if poisoned {
        match files {
            true => format!("{open_files}, then run `watchman shutdown-server`"),
            false => "run `watchman shutdown-server` once the cause is fixed".to_owned(),
        }
    } else if files {
        open_files.to_owned()
    } else if has("fs.inotify.max_user_instances") || has("number of inotify instances") {
        // The wording follows the inotify man pages: "The user limit on the
        // total number of inotify instances has been reached; increase the
        // fs.inotify.max_user_instances sysctl".
        "remove the watches no other tool uses with `watchman watch-del`, or raise \
         fs.inotify.max_user_instances"
            .to_owned()
    } else if has("fs.inotify.max_user_watches") || has("number of inotify watches") {
        "raise fs.inotify.max_user_watches".to_owned()
    } else if ends("no space left on device") {
        match cfg!(target_os = "linux") {
            true => "raise fs.inotify.max_user_watches, or free space on the device".to_owned(),
            false => "free space on the device".to_owned(),
        }
    } else {
        return None;
    };
    let said = match poisoned {
        // Watchman's header says "needs your help", which a warning cannot.
        true => "this watchman daemon is poisoned: it hit a non-recoverable condition".to_owned(),
        false => brief(why),
    };
    let said = match condition(why) {
        Some(c) => format!("{said} ({c})"),
        None => said,
    };
    Some(format!("{said}; {hint}"))
}

/// The most inotify instances a user may hold, on Linux; read once.
pub fn inotify_instances() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        static MAX: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        *MAX.get_or_init(|| {
            let text = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_instances");
            text.ok()?.trim().parse::<usize>().ok().filter(|&n| n > 0)
        })
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// Why a new watch is refused when `held` watches are near the limit of
/// `max` inotify instances; `None` when there is room. The slots kept free
/// are an eighth of the limit, between 1 and 16, for what other tools open.
pub fn too_many_watches(held: usize, max: usize, root: &std::path::Path) -> Option<String> {
    let cap = max.saturating_sub((max / 8).clamp(1, 16));
    (held >= cap).then(|| {
        format!(
            "watchman holds {held} watches (near fs.inotify.max_user_instances={max}); not \
             adding one on {}; remove the watches no other tool uses with `watchman \
             watch-del`, or raise fs.inotify.max_user_instances",
            root.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const POISON: &str = "A non-recoverable condition has triggered.  Watchman needs your help!\n\
        The triggering condition was at timestamp=1700000000: inotify_add_watch(/w) -> Too many open files";

    #[test]
    fn watchmans_wording_is_explained_and_a_path_is_not() {
        let say = |why: &str| explain(why).map(|s| s.contains("; "));
        for (why, said, last) in [
            (POISON, "non-recoverable", true),
            // A path that holds a word of another error does not hide the header.
            (
                "A non-recoverable condition has triggered.  Watchman needs your help!\n\
                 The triggering condition was at timestamp=1700000000: /w/dir is not watched/re-crawling",
                "non-recoverable",
                true,
            ),
            (
                "watchman: Too many open files",
                "ran out of open files",
                true,
            ),
            ("Too many open files.", "ran out of open files", true),
            (
                "inotify_add_watch(/w) -> The user limit on the total number of inotify \
                 instances has been reached; increase the fs.inotify.max_user_instances sysctl",
                "watch-del",
                false,
            ),
            (
                "The user limit on the total number of inotify watches was reached; \
                 increase the fs.inotify.max_user_watches sysctl",
                "max_user_watches",
                false,
            ),
            ("failed: No space left on device", "device", false),
        ] {
            let got = explain(why).unwrap_or_else(|| panic!("no line for {why}"));
            assert!(got.contains(said), "{got}");
            assert_eq!(lasting(why), last, "{why}");
            assert!(!got.contains('\n'), "one line: {got}");
        }
        for why in [
            "unable to resolve root /w/inotify/poisoned/c: no root file",
            "unable to resolve root /w/non-recoverable condition/c: No such file or directory",
            "unable to resolve root /w/too many open files/c: directory /w/x is not watched",
            "the path /w/fs.inotify.max_user_watches is not watched",
            "watchman: bad",
            "",
        ] {
            assert_eq!(say(why), None, "{why}");
            assert!(!lasting(why), "{why}");
        }
    }

    #[test]
    fn a_poisoned_daemon_says_what_triggered_it() {
        let got = explain(POISON).unwrap();
        assert_eq!(
            got,
            "this watchman daemon is poisoned: it hit a non-recoverable condition \
             (inotify_add_watch(/w) -> Too many open files); \
             watchman ran out of open files: raise its limit (`ulimit -n`, or `maxfiles` in \
             launchd on macOS), then run `watchman shutdown-server`"
                .replace("\n", " ")
                .replace("   ", " ")
        );
    }

    #[test]
    fn a_new_watch_is_refused_near_the_limit() {
        let root = Path::new("/w/sub");
        // 128 instances keep 16 free; 8 keep 1; 2 keep 1.
        for (held, max, refused) in [
            (111, 128, false),
            (112, 128, true),
            (6, 8, false),
            (7, 8, true),
            (0, 1, true),
            (5, 0, true),
        ] {
            assert_eq!(
                too_many_watches(held, max, root).is_some(),
                refused,
                "{held}/{max}"
            );
        }
        let why = too_many_watches(112, 128, root).unwrap();
        assert!(
            why.starts_with("watchman holds 112 watches (near fs.inotify.max_user_instances=128)"),
            "{why}"
        );
        assert!(why.contains("not adding one on /w/sub"), "{why}");
    }
}
