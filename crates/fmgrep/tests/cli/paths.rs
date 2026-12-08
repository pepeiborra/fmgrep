//! A PATH on an index kept outside its tree (`index --output`): where the
//! tree is, and the error when it cannot be known.

use std::path::{Path, PathBuf};

use crate::git::Sandbox;

struct World {
    sb: Sandbox,
    /// The git repository that holds the files.
    tree: PathBuf,
    /// A clone of it.
    clone: PathBuf,
    /// A `--store-docs` index of `tree`, and a files-layout one (empty when not built).
    docs: PathBuf,
    files: PathBuf,
    /// A folder outside every tree.
    out: PathBuf,
}

fn world(build_docs: bool, build_files: bool) -> World {
    let sb = Sandbox::new();
    let tree = sb.repo(
        "tree",
        &[
            ("a.c", "printk\n"),
            ("sub/b.c", "printk\n"),
            ("r.txt", "x\n"),
        ],
    );
    let clone = sb.path("clone");
    sb.git(
        sb.tmp.path(),
        &["clone", "-q", tree.to_str().unwrap(), "clone"],
    );
    let docs = if build_docs {
        sb.index(&tree, "docs").0
    } else {
        PathBuf::new()
    };
    let files = if build_files {
        let files = sb.path("files");
        let ok = sb.run(&tree, &["index", ".", "--output", files.to_str().unwrap()]);
        assert!(ok.status.success());
        files
    } else {
        PathBuf::new()
    };
    let out = sb.path("out/o");
    sb.write(&out, &[("x.c", "printk\n")]);
    World {
        sb,
        tree,
        clone,
        docs,
        files,
        out,
    }
}

/// The status, stdout and stderr of `-l printk <paths>` from `cwd`, through
/// `via`: `--index IDX` or `--server ADDR`.
fn search(sb: &Sandbox, cwd: &Path, via: [&str; 2], paths: &[&str]) -> (i32, String, String) {
    let mut args = vec![via[0], via[1], "-l", "printk", "--"];
    args.extend(paths);
    let o = sb.run(cwd, &args);
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let stdout = text(&o.stdout);
    let mut lines: Vec<&str> = stdout.lines().collect();
    lines.sort();
    (o.status.code().unwrap(), lines.join(" "), text(&o.stderr))
}

fn index(p: &Path) -> [&str; 2] {
    ["--index", p.to_str().unwrap()]
}

fn ok(got: (i32, String, String), want: &str) {
    assert_eq!((got.0, got.1.as_str()), (0, want), "stderr: {}", got.2);
}

fn err(got: (i32, String, String), want: &str) {
    assert_eq!(got.0, 2, "stdout: {}", got.1);
    let line = got
        .2
        .lines()
        .find(|l| l.starts_with("error: "))
        .unwrap_or("");
    assert_eq!(line, want);
}

const NO_CHECKOUT: &str =
    "the one this index holds; search from such a checkout, or filter its paths with -g GLOB";
fn no_checkout(path: &str, id: &str) -> String {
    format!(
        "error: {path} is in no git checkout that has commit {}, {NO_CHECKOUT}",
        &id[..7]
    )
}

#[test]
fn a_files_index_outside_its_tree_takes_a_path() {
    let w = world(false, true);
    let (t, f) = (&w.tree, index(&w.files));
    ok(search(&w.sb, t, f, &[]), "a.c sub/b.c");
    ok(search(&w.sb, t, f, &["sub"]), "sub/b.c");
    ok(search(&w.sb, &t.join("sub"), f, &["b.c"]), "b.c");
    ok(
        search(&w.sb, &w.sb.path(""), f, &["tree/sub"]),
        "tree/sub/b.c",
    );
    let abs = t.join("sub").display().to_string();
    ok(
        search(&w.sb, &w.sb.path(""), f, &[&abs]),
        &format!("{abs}/b.c"),
    );
    let outside = w.out.display().to_string();
    let got = search(&w.sb, t, f, &[&outside]);
    assert_eq!(got.0, 2);
    assert!(got.2.contains("is outside the indexed tree"), "{}", got.2);
    // A clone is not the indexed tree.
    let got = search(&w.sb, &w.clone, f, &["sub"]);
    assert!(
        got.2.contains("sub is outside the indexed tree"),
        "{}",
        got.2
    );
}

#[test]
fn stored_docs_outside_their_tree_take_a_path_in_a_checkout() {
    let w = world(true, false);
    let d = index(&w.docs);
    for root in [&w.tree, &w.clone] {
        ok(search(&w.sb, root, d, &[]), "a.c sub/b.c");
        ok(search(&w.sb, root, d, &["sub"]), "sub/b.c");
        ok(search(&w.sb, root, d, &["a.c"]), "a.c");
        ok(search(&w.sb, &root.join("sub"), d, &["b.c"]), "b.c");
        ok(search(&w.sb, &root.join("sub"), d, &["."]), "./b.c");
        // With no PATH the cwd scopes the search, as rg does.
        ok(search(&w.sb, &root.join("sub"), d, &[]), "b.c");
        let abs = root.join("sub").display().to_string();
        ok(
            search(&w.sb, &w.sb.path(""), d, &[&abs]),
            &format!("{abs}/b.c"),
        );
    }
    // Outside every checkout, and in a repository that lacks the commit.
    let outside = w.out.display().to_string();
    let other = w.sb.repo("other", &[("z.c", "printk\n")]);
    let id = w.sb.head(&w.tree);
    let want = |p: &str| no_checkout(p, &id);
    err(
        search(&w.sb, &w.sb.path(""), d, &[&outside]),
        &want(&outside),
    );
    err(search(&w.sb, &other, d, &["z.c"]), &want("z.c"));
    err(search(&w.sb, &w.out, d, &["x.c"]), &want("x.c"));
    // The cwd outside every checkout leaves the search whole.
    ok(search(&w.sb, &w.out, d, &[]), "a.c sub/b.c");
}

/// A PATH in a nested checkout that lacks the commit is searched from the
/// checkout of the cwd, which has it, as rg searches the files under it.
#[test]
fn stored_docs_take_a_path_in_a_nested_checkout_from_the_cwds_checkout() {
    let w = world(true, false);
    std::fs::remove_dir_all(w.clone.join("sub")).unwrap();
    w.sb.repo("clone/sub", &[("b.c", "printk\n")]);
    ok(search(&w.sb, &w.clone, index(&w.docs), &["sub"]), "sub/b.c");
}

/// The same for a PATH that is a link to a file of that nested checkout.
#[cfg(unix)]
#[test]
fn stored_docs_take_a_link_into_a_nested_checkout_from_the_cwds_checkout() {
    let w = world(true, false);
    std::os::unix::fs::symlink("sub/b.c", w.clone.join("link.c")).unwrap();
    std::fs::remove_dir_all(w.clone.join("sub")).unwrap();
    w.sb.repo("clone/sub", &[("b.c", "printk\n")]);
    ok(
        search(&w.sb, &w.clone, index(&w.docs), &["link.c"]),
        "link.c",
    );
}

#[test]
fn stored_docs_without_a_commit_say_to_filter() {
    let sb = Sandbox::new();
    let bare = sb.path("plain");
    sb.write(&bare, &[("a.c", "printk\n"), ("sub/b.c", "printk\n")]);
    let plain = sb.path("plain-index");
    let args = [
        "index",
        "--store-docs",
        ".",
        "--output",
        plain.to_str().unwrap(),
    ];
    assert!(sb.run(&bare, &args).status.success());
    let out = sb.path("out/o");
    sb.write(&out, &[("x.c", "printk\n")]);
    let want = |p: &str| {
        format!(
            "error: this index holds copies of the files and records neither their tree nor a \
             commit, so {p} cannot be placed in it; filter its paths with -g GLOB instead"
        )
    };
    let d = index(&plain);
    err(search(&sb, &bare, d, &["sub"]), &want("sub"));
    err(search(&sb, &out, d, &["x.c"]), &want("x.c"));
    let got = sb.run(
        &bare,
        &[
            "--index",
            plain.to_str().unwrap(),
            "-l",
            "printk",
            "-g",
            "sub/**",
        ],
    );
    assert_eq!(String::from_utf8_lossy(&got.stdout), "sub/b.c\n");
}

#[test]
fn a_server_of_stored_docs_outside_its_tree_places_a_path() {
    let w = world(true, false);
    let (_server, addr) = w.sb.serve(&w.docs, &["--no-watch"]);
    let s = ["--server", addr.as_str()];
    ok(search(&w.sb, &w.tree, s, &["sub"]), "sub/b.c");
    ok(search(&w.sb, &w.clone, s, &["sub"]), "sub/b.c");
    ok(
        search(&w.sb, &w.sb.path(""), s, &["tree/sub"]),
        "tree/sub/b.c",
    );
    let outside = w.out.display().to_string();
    let got = search(&w.sb, &w.sb.path(""), s, &[&outside]);
    assert_eq!(got.0, 2);
    assert!(
        got.2.contains(&format!(
            "{outside} is in no git checkout; search from a checkout of"
        )),
        "{}",
        got.2
    );
}

#[test]
fn a_server_of_a_files_index_outside_its_tree_places_a_path() {
    let w = world(false, true);
    let (_server, addr) = w.sb.serve(&w.files, &["--no-watch"]);
    let s = ["--server", addr.as_str()];
    ok(search(&w.sb, &w.tree, s, &["sub"]), "sub/b.c");
    ok(
        search(&w.sb, &w.sb.path(""), s, &["tree/sub"]),
        "tree/sub/b.c",
    );
    let got = search(&w.sb, &w.clone, s, &["sub"]);
    assert!(got.2.contains("sub is outside"), "{}", got.2);
}
