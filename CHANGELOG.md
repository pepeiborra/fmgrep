# Changelog

## 0.3.0 (unreleased)

Every change below is against 0.2.0.

### Breaking changes

- `fmgrep trust` is a command: search for the word with `fmgrep -- trust`.
- The files that 0.2.0 kept in the cache directory (`*.json`, `*.pin`, `*.said` and `*.json.lock`) are not read. The first search through a server from a git checkout, or of a local index that watchman watches, asks again and writes one `*.bin` file for the tree. Delete the old files; fmgrep leaves them.
- An index written by 0.2.0 is refused, and the error says to re-run `fmgrep index`: the index format is now 10, where 0.2.0 wrote 9, and a shard now indexes each empty file as a document. Run `fmgrep index` again; a client and a server must be the same version.
- For `docfm` users: `FmIndex::locate`, `Cursor::locate`, `Cursor::locate_all` and `Cursor::locate_stats` return a `Result`. A blob that is damaged where a locate reads fails it with `Error::Corrupt`, where 0.2.0 panicked with `corrupt docfm index`.
- For `docfm` users: `FmIndex::view` no longer checks the data of a blob, only its header and that its sections fit; call `FmIndex::verify` for the checks that `view` made in 0.2.0.

### New

- The code is split into crates: `fmgrep-index` (the index and its search), `fmgrep-vcs` (what fmgrep reads of git) and `fmgrep-watchman` (the watchman client) join `msbwt`, `docfm-bits`, `docfm` and `fmgrep`, each its own package. The `fmgrep` command is the same.
- `fmgrep serve --log-queries` prints one JSON line on stderr for each request: what it searched, how it ended, counts and timings.
- `fmgrep status --verify [PATH]` checks the end counts, the code totals, the marks total and the sentinel sample of every shard of the local index, and exits 2, naming the shard, when one is wrong. Damage elsewhere in the data can go unseen. It cannot be combined with `--server`. A search no longer does this check.
- `docfm::FmIndex::verify` checks the digit counts, code totals, marks total and sentinel sample of a blob: the checks that `FmIndex::view` made in 0.2.0.
- A `.fmgrep` file holding `HOST:PORT` names the server for searches below it. It is used only for a host you trust with `fmgrep trust HOST[:PORT]` (loopback always), and then wins over `FMGREP_SERVER`; `fmgrep index` then needs `--output`. See [docs/shared-server.md](docs/shared-server.md#set-up-the-clients).

### Changed

- A search through a server from outside a checkout of the served commit warns when the client's global git excludes file is not empty: `warning: the global excludes file PATH is not applied to the server's answer; the server applied its own when it indexed`; from a checkout of it the client applies its own file. `--ignore-local-changes` silences it. 0.2.0 did not say so.
- `fmgrep index` warns when git's global excludes file hides files from the tree, with how many: `warning: the global excludes file PATH hides 2 entries from the index, such as out/` (a folder is one entry). 0.2.0 left them out without a word.
- A search from a git checkout asks git less. It finds the repository, HEAD, git's settings, the index and the attributes by reading their files, and keeps git for `status`, `diff-tree` and what must read git objects. Git processes of the first search of a checkout, without watchman, in a repository that converts nothing (counted with a `git` shim on `PATH`):

  | | 0.2.0 | now |
  |---|---|---|
  | `cat-file`, `config`, `rev-parse` | 3 | 0 |
  | `ls-files` | 3 | 0 |
  | `status` | 1 | 1 |

  A repository with reftable refs still asks git for HEAD and its settings. On macOS with Apple's git, the first read of the installation's config file runs `git config` once, and a global excludes file with a pattern adds `ls-files -c -i`: two processes more than the table shows.

  A filter that is configured but that no file uses (git-lfs set up globally, say) starts no probe: 0.2.0 ran one `git ls-files` for each of its `clean`, `smudge` and `process` settings, three for git-lfs, in a repository whose attributes never name it.
- A later search of a tree that watchman watches asks it a clock and one query, which also gives the next token, over one connection: two commands where 0.2.0 sent five. The tokens are the same.
- A search keeps what it learned of a tree, its records, pins and notes, in one binary file in the cache directory: `<tree name>-<16 hex digits>.bin`. 0.2.0 wrote a JSON file for each tree and index, for each checkout and commit, and for each pin and note of a warning. A cache file that is cut, changed or of another version is not an error: the search asks git or checks every file as it does without one, and writes the file anew. A search that finds nothing new leaves the file as it is, with no write and no rename, and so does `fmgrep status`; 0.2.0 saved its record after every search that asked watchman, for a token a few milliseconds newer. The file is written when a path, an input, the daemon or the watch changed, or the token is more than an hour old. It keeps the records of the last eight served commits of a checkout and of the last two local indexes of a tree, where 0.2.0 kept one file for each.
- Searches started together in a checkout with no record wait for the one that asks git in a blocking `flock`, for at most 2 s, where 0.2.0 polled for the lock every 20 ms. The lock file is no longer truncated each time it is opened.
- A search through a server from a git checkout passes the checkout's local ignore rules (`.gitignore`, `.ignore`, `.rgignore`, `.git/info/exclude` and the global git excludes file, up to 64 terms when no `!` negation appears in an ignore file that is read; an ignore file inside an ignored directory, such as `out/.gitignore`, is not read) to watchman so ignored build output (`out/`, `target/`) no longer sends the checkout past the 10,000-path limit back to git; 0.2.0 received every ignored change. Known limit on macOS: a build that writes about 16,000 files at once can overflow the FSEvents queue, and a search made within about a second of its end can miss an edit made at the end of the burst; 0.2.0 asked git after more than 10,000 changed paths ([docs/watchman.md](docs/watchman.md#a-large-burst-of-files-on-macos)).
- On Linux, fmgrep tells a network filesystem (NFS, CIFS, 9p, Ceph and the like) by `statfs(2)`, once for each device, and reads `/proc/self/mountinfo` only for a FUSE tree, to tell `virtiofs` from bindfs or EdenFS. 0.2.0 parsed the mount table at every search. A tree on a network filesystem is still refused.
- A watchman that is poisoned or out of open files is asked once: fmgrep prints its own words with what to do (`watchman shutdown-server`, `ulimit -n`) and checks every file, instead of failing the same way at every call. A limit of inotify watches or instances is explained with the sysctl to raise (`fs.inotify.max_user_watches`). On Linux, fmgrep no longer asks watchman for a watch when it holds nearly all the inotify instances the system allows, which poisons it. See [docs/watchman.md](docs/watchman.md).
- A search with no matches from a subdirectory checks that a file was searched from the files the cwd and globs keep, plus the files added since indexing. It also refuses a damaged path among those files, with exit 2 and the error; 0.2.0 ended with exit 1 and no message. 0.2.0 read the path table of the whole index again.
- A search through a server from a checkout whose changed files match nothing prints the server's output as it comes, as for a clean checkout, instead of one frame per file. The request has a new field `render_corpus` ([docs/protocol.md](docs/protocol.md)) that adds the client's files and bytes to `--stats`.
- A search from a subdirectory, or with PATHs, or with globs that have a literal folder prefix, opens only the shards that hold the files it keeps. A server and `fmgrep status --verify` open every shard. 0.2.0 opened them all.
- A search with a local index leaves the unmapping of the index to the process exit, and finds the index once. `FMGREP_VERBOSE` no longer shows the `locate` and `drop` rows ([docs/tuning.md](docs/tuning.md#spans)).
- A search opens an index by checking each shard's header and that its sections fit, and reads none of the data, so the open does not grow with the index. A shard whose data is damaged can give a wrong count, or fail the search with `error: ...: corrupt docfm blob` and exit 2; it never panics. 0.2.0 made these data checks, and read the marked rows, when it opened each shard, and refused a shard that failed them; `fmgrep status --verify` now makes them. `fmgrep index` still checks each new shard.
- A search opens the manifest without a pass over its per-file tables. It checks the last end of the paths and of the documents, and each path and document when it reads it: a damaged end fails the search that reads it, with exit 2 and an error that names `manifest.bin` and says to re-run `fmgrep index`, and no other search. 0.2.0 checked every path end at each open, and a search of an index with `--store-docs` built the offset of every document before it read the first. The manifest records where each document ends, and `fmgrep status --json` still prints `doc_lens`. The manifest read-ahead of its tables is gone.
- A search builds its thread pools once for the process; 0.2.0 built one for each fetch of documents and each stat pass of more than 64 files. A search that reads at most 4 unchanged documents of 1 MiB together reads them on the calling thread, and an index of at most 2 shards opens them there; a few large files are still read in parallel. A search of a stored-docs index starts no thread to check for changes, since it has none to find. With `RAYON_NUM_THREADS=1` the fetches, the document reads of `fmgrep index` and the stat passes run on the calling thread.
- `fmgrep serve` keeps the read buffers of documents of 1 MiB or more for its next queries, up to 128 MiB in all; 0.2.0 allocated a new one for each read.
- A search that asks watchman reads no path of the manifest when it reports nothing, and reads only the paths it touches when it reports some; 0.2.0 checked every path first. When it reports nothing, only the ignore files outside the tree, in the root and the racy ones are statted (see [docs/index-format.md](docs/index-format.md#ignoresstamps)), where 0.2.0 statted every ignore file in `ignores.stamps`. Those two files are now tables that a search maps and reads one row at a time, with a `fstatat` of each name on Unix; a damaged row fails the search that reads it, with exit 2 and an error that names the file and says to re-run `fmgrep index`, as a damaged `manifest.bin` does; 0.2.0 refused the whole file at its open, with exit 2, when a path of it was not UTF-8, whatever the search needed. After `fmgrep index`, restart a running `fmgrep serve`: it keeps the old files mapped, and every query that reads the damaged row fails until then. An ignore file edited in the tree stays in the saved baseline until it is put back. The check that the manifest lists its files in order is gone.
- A client gives up on a server that does not accept the connection within 3 s for each of its addresses, with the cause `connection timed out`; 0.2.0 waited for the system's timeout, about 75 s on macOS.
- `fmgrep serve` answers up to 16 connections at once, each in the order of its requests, and closes a connection that is idle for 5 minutes. 0.2.0 answered one connection at a time until EOF: a client that kept its connection open, or stalled between its status and its query, delayed every other client.
- `fmgrep serve` refuses repeated `jsonrpc`, `id`, `method`, or `params` fields with -32600 and repeated query parameters with -32602. 0.2.0 kept the last value of those fields. An `invalid params` message for params that do not fit ends with ` at line L column C`.

### Fixed

- `fmgrep index` of a tree of only empty files indexes it; it panicked (exit 101). A search of it finds nothing, exit 1.
- `--stats` works with `-c`, `--count-matches` and `-l`, and prints rg's block after their lines. It was refused with exit 2.
- A search with a PATH now works on a `--store-docs` index kept outside its tree (`fmgrep index --store-docs --output IDX`), from a git checkout of the indexed commit. It used to fail with `a PATH needs the indexed tree`. Without a recorded commit, the error says to filter with `-g`.
- A PATH that is a symlink to a file or directory inside the indexed tree is searched as its target and printed under the name you typed, as in rg. This holds for a local index and through a server. It used to fail with `not in the index`, exit 2.
- `fmgrep index --store-docs` records the served commit when the global git ignore file, `.git/info/exclude` or an `.ignore` or `.rgignore` above the checkout hides no tracked file. Any pattern there refused it. The reason now names the tracked file that is hidden.
- A file with control bytes and no NUL byte (a protobuf, a text file starting with `%PDF-`) is indexed and found, as rg finds it. It was skipped as binary: `rg -c static` printed 4 for a 20 KB protobuf file and `fmgrep -c static` printed nothing.
- A repository with `eol=crlf` in its own `.gitattributes` (`*.bat eol=crlf`: LF in the commit, CRLF on disk, git status clean) can now record its commit, and a clone of it merges its changes; 0.2.0 refused both. A checkout that still holds LF in such a file (never checked out again) records no commit, so that clients warn; 0.2.0 recorded it.
- `fmgrep index --store-docs` of a git worktree or a repo-tool checkout records the served commit while watchman writes sync cookies into its root; a search or a watchman check during the build used to give `the folder . changed during the build` and no commit, so a shared server answered `local changes are ignored`. The build now compares the index with HEAD's tree under HEAD's own ignore files, not with the checkout's folders, so it also refuses an ignore file edited and restored with the same size and time, or a nested `.git` made during the walk, when that changed which files were indexed; 0.2.0 recorded those wrongly.
- Each warning and note on stderr is written as one line with one write call, so processes that share a pipe no longer cut each other's lines (up to the pipe's atomic write size: 512 bytes on macOS, 4 KiB on Linux), and a stderr pipe whose reader has gone (`2>&1 | head -1`) no longer makes `fmgrep index -v`, or a search that prints a note, panic (exit 101; `index -v` wrote no index). 0.2.0 wrote a line in several pieces.
- A checkout whose settings hide only carriage returns from git status (`eol=lf`, `text`, `text=auto`, `core.autocrlf=input`) merges its local changes; 0.2.0 warned and answered with the server's results alone. The limit: a file saved with CRLF endings and then staged is clean for git status, so a pattern can answer differently from rg (`needle\r` misses it, `needle$` finds it). A file with the legacy `crlf` attribute under `core.eol=crlf` now gets the server's answer and the warning that git converts files; it was missed silently.
- A checkout whose `.gitattributes` was deleted or edited while its files still hold the bytes of a conversion the commit applied (`ident`, `filter=up`, `working-tree-encoding`, `text`, `eol=crlf`) falls back, and the warning names that attribute; an edit that drops no conversion still merges its changes; in a partial clone that lacks the commit's `.gitattributes` it falls back and says it cannot read them. 0.2.0 merged after an edit that dropped the attribute and missed the expanded `$Id: ...$`.

## 0.2.0 (2026-11-25)

This release breaks the command line and the index of v0.1.0. Rebuild every
index, and read the table below before you script a search. Details are in
[docs/usage.md](docs/usage.md).

### Breaking changes

- An index of v0.1.0 is refused: remove `.fmgrep` and run `fmgrep index` again. The format is now 9.
- The manifest is `manifest.bin` now: read it with `fmgrep status --json`, not `jq`.
- An index holds the files that `rg --files` lists, minus binary files. Ignored and symlinked files are now left out, as hidden files already were.
- A PATTERN is a regex, as in rg. `-F` makes it text. The slashes of `/re/` are now text.
- The first argument is the PATTERN and every other is a PATH, as in rg. Give several patterns with `-e`.
- A PATH that does not exist, or that the index lacks, is an error (exit 2). The other PATHs are still searched.
- An empty pattern matches every line, as in rg.
- Piped output prints `path:text`, with no headings and no line numbers, as rg does.
- `fmgrep status` is a command: search for the word with `fmgrep -- status`. The flag `--status` is gone.
- `fmgrep serve` needs watchman, and exits 2 without it. Pass `--no-watch` to serve a tree that does not change.
- On a tree of 50,000 files or more, fmgrep starts a watchman daemon when none runs ([docs/watchman.md](docs/watchman.md)).
- `FMGREP_JOURNAL` is ignored. Point `WATCHMAN_SOCK` at a path where no daemon listens to keep fmgrep away from watchman.
- The serve protocol changed: use one fmgrep version on client and server ([docs/protocol.md](docs/protocol.md)).
- `--json` and `--approx-counts` of several `-e` patterns report one expression, with a line for each pattern.
- The library no longer exports `regex_pattern`.

| v0.1.0 | now |
|---|---|
| `fmgrep 'a.b'` finds the text `a.b` | `fmgrep -F 'a.b'`; `'a.b'` also finds `axb` |
| `fmgrep '/Dyn[A-Z]\w+/'` | `fmgrep 'Dyn[A-Z]\w+'` |
| `fmgrep A B` searched for `A` and for `B` | `fmgrep -e A -e B`: one search, the lines with either |
| `fmgrep --and A B` | `fmgrep --and -e A -e B` |
| `fmgrep A nope.txt` also searched for `nope.txt` | `error: nope.txt: No such file or directory`, exit 2 |
| `fmgrep --server ADDR --status` | `fmgrep status --server ADDR --json` |

`--expr` does not change: a word is a literal and `/re/` a regex.

### New

- `-e`/`--regexp`, `-F`/`--fixed-strings`, `-s`/`--case-sensitive` and `-S`/`--smart-case`, as in rg.
- `-w`/`--word-regexp` and `-x`/`--line-regexp`, as in rg.
- `--no-ignore`, `-u`, `--hidden`, `-L`, `-a`, `-z`, `--pre`, `-E` and `-v` are refused with a reason, not as an unexpected argument.
- `cargo install fmgrep` needs no C compiler.
- `FMGREP_SERVER=HOST:PORT` searches a shared `fmgrep serve` from your own checkout, with your local edits, new files and commits included ([docs/shared-server.md](docs/shared-server.md)).
- `--ignore-local-changes` prints the server's answer alone.
- Through a server, a PATH into another checkout searches that checkout when it holds the served commit. Otherwise the search says why.
- A search warns when it must ignore your local changes, and says why.
- A local `.fmgrep` above the cwd wins over `FMGREP_SERVER`, with a warning. It is also used when `--server` cannot be reached.
- `fmgrep index --store-docs` of a git checkout records the commit it holds. `--require-served-commit` makes that an error when it cannot.
- `fmgrep status` says which index or server a search uses, what it holds and what changed since the build ([docs/usage.md](docs/usage.md#status)).
- `--stats` prints rg's statistics after the matched lines.
- Files that start with a UTF-16 byte order mark are indexed and searched, as in rg.
- A file new since the index that a search cannot read gets a warning, as an indexed file does. It used to drop out silently.
- A search that cannot use watchman says why, once, and checks every file.
- An ignore file edited after the index applies to the next search, with a warning.
- `FMGREP_VERBOSE=1` prints how long each phase of a search took.

### Faster

- The index is about half the size: 2.2 GB on Chromium, down from 4.6 GB ([BENCHMARKS.md](BENCHMARKS.md)).
- A regex with a literal in it reads far fewer files.
- A `-i` search with a PATH or a glob is faster.
- A search without a server opens its index sooner.
- A search waits at most 100 ms for watchman's answer, not 1 to 5 s.
- Finding the daemon can add up to 500 ms, when no earlier search left a record of it.

### Fixed

- Output matches rg for adjacent coloured matches, empty `-o` matches, `--json -U` and `-o '\A...'`.
- `fmgrep index` no longer fails on a file name with a backslash in it.
- A file over 2 GiB is skipped with a warning. It failed the whole index.
- `fmgrep index` leaves out a file deleted while it runs, with a warning, instead of failing with exit 2.
- `fmgrep serve` asks watchman before each query, so a query no longer misses a change saved just before it.
- A search could miss a change while watchman was still reading the tree.
- A tree on NFS, or shared by a virtual machine, is checked in full: watchman does not see edits made elsewhere.
- `fmgrep index` of a big tree no longer waits 5 s for watchman, and later searches stay fast.
- A query that panics in `fmgrep serve` now gets error -32603, and the server goes on serving other queries.
- A served search that fails mid-way prints what it found, then the error, as a local search does.
- An idle `fmgrep serve` on Linux no longer keeps 8 cores busy and grows by 550 MB.
- A file that two PATHs reach, or a PATH given twice, prints once for each PATH, as in rg. It printed once.
