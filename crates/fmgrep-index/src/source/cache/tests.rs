use super::*;

fn token(clock: &str) -> Token {
    Token {
        sock: "/run/watchman/sock".into(),
        watch: "/src".into(),
        relative: "linux".into(),
        clock: clock.into(),
    }
}

fn inputs(entries: &str) -> Inputs {
    Inputs {
        git: vec!["/src/.git/HEAD".into(), "/src/.git/index".into()],
        stamps: vec![
            ("/src/.git/HEAD".into(), Some((23, -5))),
            ("/x".into(), None),
        ],
        env: vec![
            ("HOME".into(), Some("/h".into())),
            ("GIT_ATTR_SOURCE".into(), None),
        ],
        index: "/src/.git/index".into(),
        moves: vec!["/src/.git/HEAD".into()],
        entries: entries.into(),
        settings: "00ff".into(),
        prune: Some(vec!["**/out/**".into()]),
    }
}

fn commit(id: &str, clock: &str) -> CommitRecord {
    CommitRecord {
        inputs: Inputs::default(),
        id: id.into(),
        token: token(clock),
        baseline: vec!["a.c".into(), "é/ü.c".into()],
    }
}

fn full() -> Cache {
    let mut cache = Cache::default();
    cache.put_commit(commit("abc", "c:1:2"), inputs("e1"));
    cache.put_index(IndexRecord {
        dir: "/src/.fmgrep".into(),
        started_ns: 7,
        token: token("c:1:3"),
        baseline: None,
    });
    cache.pin("h:7", Some("abc"));
    cache.say(Some(("abc".into(), "no daemon".into())));
    cache
}

#[test]
fn a_cache_reads_back_what_was_written() {
    let cache = full();
    let bytes = cache.encode("/src/linux");
    assert!(bytes.starts_with(b"fmcache\0"));
    assert_eq!(Cache::decode(&bytes, "/src/linux"), Ok(cache));
    let empty = Cache::default();
    assert_eq!(Cache::decode(&empty.encode("/"), "/"), Ok(empty));
}

/// A file cut anywhere, with any byte changed, of another version, magic
/// or tree, is an error, never a panic.
#[test]
fn a_damaged_cache_is_an_error() {
    let bytes = full().encode("/src/linux");
    for n in 0..bytes.len() {
        assert!(
            Cache::decode(&bytes[..n], "/src/linux").is_err(),
            "cut at {n}"
        );
    }
    for i in 0..bytes.len() {
        let mut changed = bytes.clone();
        changed[i] ^= 0x55;
        assert!(Cache::decode(&changed, "/src/linux").is_err(), "byte {i}");
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(Cache::decode(&longer, "/src/linux").is_err());
    let mut next = bytes.clone();
    next[8..12].copy_from_slice(&(VERSION + 1).to_le_bytes());
    let why = Cache::decode(&next, "/src/linux").unwrap_err();
    assert_eq!(why, "was written by another fmgrep version");
    let why = Cache::decode(&bytes, "/src/other").unwrap_err();
    assert_eq!(why, "was written for another tree");
    assert!(
        Cache::decode(b"{\"v\":2}", "/src/linux")
            .unwrap_err()
            .contains("not an fmgrep")
    );
}

/// A length that claims more than the file holds is refused before
/// anything is allocated for it.
#[test]
fn a_huge_length_is_refused() {
    let mut body = Vec::new();
    u32::MAX.put(&mut body);
    assert!(Vec::<String>::get(&mut Reader(&body)).is_err());
    assert!(String::get(&mut Reader(&body)).is_err());
}

/// A file whose cache is followed by more bytes, with its checksum right, is
/// refused: nothing writes such a file.
#[test]
fn bytes_after_the_cache_are_refused() {
    let bytes = full().encode("/src/linux");
    let mut longer = bytes[..bytes.len() - 8].to_vec();
    longer.push(0);
    let sum = fnv_with(FNV_BASIS, &longer);
    longer.extend_from_slice(&sum.to_le_bytes());
    let why = Cache::decode(&longer, "/src/linux").unwrap_err();
    assert_eq!(why, "is malformed (trailing bytes)");
}

/// The eight newest commits keep a record, each with the inputs it rested
/// on: the inputs of one end no other record.
#[test]
fn commits_keep_eight_each_with_its_inputs() {
    let mut cache = Cache::default();
    for i in 0..9 {
        assert!(cache.put_commit(commit(&format!("r{i}"), "c:1:1"), inputs("e1")));
    }
    let ids: Vec<_> = cache.commits.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["r8", "r7", "r6", "r5", "r4", "r3", "r2", "r1"]);
    assert!(
        !cache.put_commit(commit("r8", "c:1:1"), inputs("e1")),
        "no change"
    );
    assert!(cache.put_commit(commit("r8", "c:1:2"), inputs("e2")));
    assert_eq!(cache.commits[0].inputs, inputs("e2"));
    assert_eq!(cache.commits[1].inputs, inputs("e1"), "r7 keeps its own");
    assert_eq!(cache.commits.len(), 8);
}

#[test]
fn pins_and_notes_change_only_when_they_differ() {
    let mut cache = Cache::default();
    assert!(!cache.pin("h:7", None));
    assert!(cache.pin("h:7", Some("a")));
    assert!(!cache.pin("h:7", Some("a")));
    assert!(cache.pin("h:7", Some("b")));
    assert!(cache.pin("h:8", Some("a")));
    assert_eq!(
        cache.pins,
        [("h:8".into(), "a".into()), ("h:7".into(), "b".into())]
    );
    assert!(cache.pin("h:7", None));
    assert_eq!(cache.pins.len(), 1);
    assert!(!cache.say(None));
    assert!(cache.say(Some(("a".into(), "why".into()))));
    assert!(!cache.say(Some(("a".into(), "why".into()))));
    assert!(cache.say(None));
}

#[test]
fn an_update_writes_only_a_change_and_replaces_a_damaged_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cache/linux-1.bin");
    let root = "/src/linux";
    assert!(!update(&path, root, |_| false).unwrap());
    assert!(!path.exists(), "nothing changed, nothing written");
    assert!(update(&path, root, |c| c.pin("h:7", Some("a"))).unwrap());
    let written = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    assert!(!update(&path, root, |c| c.pin("h:7", Some("a"))).unwrap());
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        written
    );
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
    std::fs::write(&path, b"garbage").unwrap();
    assert!(
        Cache::read(&path, root)
            .unwrap_err()
            .contains("is malformed")
    );
    assert!(update(&path, root, |c| c.pin("h:8", Some("b"))).unwrap());
    let cache = Cache::read(&path, root).unwrap();
    assert_eq!(
        cache.pins,
        [("h:8".into(), "b".into())],
        "the damaged file is gone"
    );
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        Cache::read(&path, root).unwrap_err(),
        "no record of an earlier search"
    );
}

/// Writers of one file, from several threads, never share a temporary
/// file: none fails, none is left, and what remains is one whole file.
#[test]
fn concurrent_writers_use_files_of_their_own() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t.bin");
    std::thread::scope(|s| {
        for t in 0..8 {
            let path = &path;
            s.spawn(move || {
                for i in 0..25 {
                    let id = format!("{t}-{i}");
                    update(path, "/r", |c| c.pin("h:1", Some(&id))).unwrap();
                }
            });
        }
    });
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    assert_eq!(Cache::read(&path, "/r").unwrap().pins.len(), 1);
}

#[test]
fn a_long_cache_filename_can_be_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(format!("{}.bin", "x".repeat(236)));
    std::fs::write(&path, b"old").unwrap();
    assert!(update(&path, "/r", |c| c.pin("h:7", Some("a"))).unwrap());
    assert_eq!(Cache::read(&path, "/r").unwrap().pins.len(), 1);
}
