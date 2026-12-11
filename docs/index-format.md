# Index format

The on-disk layout `fmgrep index` writes (manifest format 10): what each
file holds and the rules a reader relies on.

## Directory

`fmgrep index PATH` writes `PATH/.fmgrep/` (`--output DIR` elsewhere). The
directory must not already exist. `manifest.bin` is written last, so an
interrupted build leaves nothing queryable, and a failed build removes the
directory. It is written to `manifest.bin.tmp`, which is synced and then
renamed to `manifest.bin`: a crash leaves the whole manifest or none.

| file | present | holds |
|---|---|---|
| `manifest.bin` | always | the document list, length tables and blob inventory |
| `blobs.shard` | always | one docfm blob per shard, concatenated |
| `docs.stamps` | default | one mtime per document, and the file length of each UTF-16 one |
| `dirs.stamps` | default | every walked directory's `(size, mtime)` |
| `ignores.stamps` | default | every ignore file's `(size, mtime)` |
| `docs.shard` | `--store-docs` | the documents, concatenated |

A search opens the index at `--index PATH` (default: the current
directory) if one is there, else the `.fmgrep` of the nearest directory
above it. A default index reads documents from the parent of its `.fmgrep`
directory, so a tree moved with its index keeps working. An index written
with `--output` reads them from the manifest's `corpus_root`.

## manifest.bin

The manifest holds these fields. `fmgrep status --json` prints them as one
JSON object on one line, in this order.

| field | type | meaning |
|---|---|---|
| `format` | u32 | `10` |
| `store_docs` | bool | documents are in `docs.shard`, not read from the tree |
| `num_docs` | u64 | documents indexed |
| `num_bytes` | u64 | sum of the document lengths |
| `bom_bytes` | u64 | leading UTF-8 BOM bytes over all documents |
| `index_size_bytes` | u64 | the structures' size, plus the document text with `store_docs`; an accounting figure, not a file size |
| `build_time_us` | u64 | the index wall: walk, construction, blob flush and the check of the served commit |
| `index_started_ns` | i64 | when the index began, before it listed or read anything, in ns since the epoch |
| `files` | [string] | corpus-relative path per document, by id |
| `blobs` | [string] | one `shard-<start>-<end>.bin` label per shard |
| `doc_lens` | [u64] | byte length per document, parallel to `files`; the manifest holds them as `doc_ends`, where each document ends ([Layout](#layout)) |
| `blob_lens` | [u64] | byte length per blob, parallel to `blobs` |
| `corpus_root` | string | absolute path of the tree; present iff not `store_docs` |
| `commit` | `{vcs, id}` | the served commit: the commit whose files the documents are, byte for byte; only with `store_docs`, and optional |
| `why_no_commit` | string | why the index records no `commit`, as the build's note says it; only with `store_docs`, and without a `commit` |

`num_bytes - bom_bytes` is the `bytes_searched` that rg reports for the
tree, because rg's searcher strips a leading BOM.

`fmgrep status [PATH]` chooses the index or server as a search started
in PATH (default: the current directory) does, and fails where that
search fails before it searches, with its words. Its first line names
what the search uses: `a search here uses the local index DIR`, with
the note that the search warns when it passes over a server. For an
index, it reads the manifest and opens the index as a search does, and
refuses what a search refuses there, a `blobs.shard` of the wrong
length included. It prints one `name: value` line per scalar field,
plus `shards` (the number of blobs), then `commit: git <id>` when the
manifest records a served commit.

Of the files layout, status then runs the search's check of what
changed ([staleness](#staleness), [watchman](#watchman)) as a search
runs it, without the index load or a query, and prints what it did:
one `changes:` line for how it learned what changed, and one for each
line a search warns about it, in the same words (on stdout only);
`since the index: N stale, N added, N gone`; `ignore files changed
since the index:` and their names, or `none` (no line when the index
recorded no walk); and `record: PATH` for the record it saved, else
`record: none saved`. The search's note on the stale files, and each
file it finds missing, print on stderr, as in a search. The check reads
every path, so a damaged path fails status as it fails a search. Of
`--store-docs` status reads no path, and so answers on an index whose
path text is damaged ([checks](#checks)).

Status does not load the index from the shards. What that load refuses
fails a search, not status: labels that do not partition the documents,
a shard whose header is damaged, an index that covers another number of
files than the manifest records. `fmgrep status --verify [PATH]` loads
the local index at or above PATH and also checks the data of every shard
at a few points, which a search does not: see [the shard blob](#blobsshard).
It prints the usual status after, and exits 2 with the shard's label when a
shard fails.

`fmgrep status --json` prints one JSON object on one line: the fields
above, in that order, then what status found: `uses` (the index
directory), `note`, `learned` (`"stored"`, `"not_due"`, `"checked"`, or
`{"answered": {"named": N, "kept": N}}`), `warned` (the lines),
`stale`, `added`, `gone`, `ignores` (the names, or null) and `record`
(the path, or null). It checks every path first. A script reads the
paths with `fmgrep status --json | jq -r '.files[]'`.

### Layout

Integers are little-endian, of the widths below, with no alignment and no
padding. The header is 96 bytes:

| offset | width | holds |
|---|---|---|
| 0 | 8 | the magic `fmmanif` and a NUL byte |
| 8 | 4 | `format` |
| 12 | 4 | flags: bit 0 is `store_docs`; every other bit is 0 |
| 16 | 8 | `num_docs` |
| 24 | 8 | `num_bytes` |
| 32 | 8 | `bom_bytes` |
| 40 | 8 | `index_size_bytes` |
| 48 | 8 | `build_time_us` |
| 56 | 8 | `index_started_ns` |
| 64 | 8 | shards: the number of `blobs` |
| 72 | 8 | bytes of `corpus_root`; 0 when absent |
| 80 | 8 | bytes of the served commit; 0 when absent |
| 88 | 8 | bytes of `why_no_commit`; 0 when absent |

The sections follow, in this order, each right after the one before:

| section | bytes | holds |
|---|---|---|
| `doc_ends` | 8 per document | where each document ends in the documents, concatenated: the sum of the lengths up to and with it; the last is `num_bytes` |
| path ends | 8 per document | where each path ends in the path text |
| `blob_lens` | 8 per shard | one u64 per shard |
| label ends | 8 per shard | where each label ends in the label text |
| `corpus_root` | its length | UTF-8 |
| served commit | its length | UTF-8: the VCS, one space, the id |
| `why_no_commit` | its length | UTF-8: why the index records no served commit |
| label text | the last label end | the `blobs` labels, joined |
| path text | the last path end | the `files` paths, joined, by id |

A path starts where the one before it ends; the first starts at 0. Labels
follow the same rule. The file ends where the path text ends. One count
gives the length of two tables: `num_docs` for `files` and `doc_ends`,
shards for `blobs` and `blob_lens`.

The served commit section holds `git 1a2b...`: the VCS, one space, then
the full commit id. It is empty, with a length of 0, when the index
records no commit.

The `why_no_commit` section holds the reason that the build's note gave
for recording no commit, as text: `the checkout holds a submodule
(agents/internal)`. It is empty, with a length of 0, when the index
records a commit and for an index without `--store-docs`, which never runs
git. `fmgrep status` of the index prints it, and `--json` has it as
`why_no_commit`. A server's `status` reports it, and a client that cannot
compare its checkout for want of a served commit says it
([protocol.md](protocol.md#from-a-checkout)). It is not a promise about the text: the words are
git's and fmgrep's, and can name paths of the machine that built the
index.

Format 10 writes where each document ends where format 9 wrote its length,
so a search sizes a document, or any run of them, from two ends. An index
of 0.2.0 has format 9: it is refused by its number, and `fmgrep index`
again writes format 10. Format 9 added the `why_no_commit` length and
section to format 8, which no release wrote.

### Checks

A load maps `manifest.bin` and reads its header, then its tables. It
refuses, with exit 2:

- a file that does not start with the magic;
- a `format` other than 10, read before anything else, naming the remedy:
  re-run `fmgrep index`. Old indexes are refused, never upgraded. An
  index of format 7 or older has a `manifest.json` instead, and is refused
  by the format that file records;
- flag bits other than bit 0;
- a file size other than the one the counts, the lengths and the last ends
  give (`is truncated`, or bytes past the last section). The counts are
  checked against the file size before any table is read;
- a last document end other than `num_bytes`;
- label ends that go back, or inside a character;
- a `corpus_root`, served commit, `why_no_commit` or label that is not UTF-8;
- a served commit that is not a VCS name (lowercase ASCII letters and
  digits), one space and an id of lowercase hex digits;
- a `corpus_root` that is present with `store_docs`, or that is absent or
  relative without it;
- a served commit without `store_docs`;
- a `why_no_commit` without `store_docs`, or beside a served commit;
- `bom_bytes > num_bytes`;
- labels that do not partition `0..num_docs`, or a `blobs.shard` whose
  length is not the sum of `blob_lens`.

The path text and the ends of the paths and the documents are not read
at load: a search uses a few of them, and only the last end of each
table is checked there. A path is checked when it is read, and refused,
with exit 2, if its range is not between the end before it and the last
end (the refusal says the manifest "records an invalid range for path
N"), if it is not UTF-8 or if an end cuts it inside a character (it says
the manifest "holds a path that is not UTF-8"). A document is checked as
the search reads it: its range must lie between the end before it and
the last end, or the refusal says the manifest "records an invalid range
for document N"; a search that reads no such document does not see the
damage. A search checks every path a term may print before it prints the
first line of that term, and every path a PATH or glob filter reads,
even one it would not print. A request of several terms, which the CLI
does not send, prints the terms before the one that reads the damaged
path, then stops. What reads every path checks all of the text once,
first: a search or `fmgrep status` of the files layout, at load; `fmgrep
serve`, at start; `fmgrep status --json`. That check says "holds a path
that is not UTF-8", or names the first path an end "cuts inside a
character". So a damaged path is refused by the first command that reads
it; `fmgrep status` of `--store-docs` without `--json`, and a search of
`--store-docs` that reads only other paths, answer.

A refusal of the bytes names the file and ends with "re-run `index`".

A server maps the index at start and keeps it mapped. It checks every path
of `manifest.bin` at start, so a damaged one stops it from starting; a
damaged row of `dirs.stamps` or `ignores.stamps` shows when a query reads
it, and that query and every later one fail with the same one-line error.
Either way the remedy has two steps: re-run `fmgrep index`, then restart
`fmgrep serve`, which does not read the new files while it runs.

## Documents

The walk under PATH defines the document set:

- every file `rg --files` lists, sorted by relative path; ids are positions
  in that order. As in rg, `.gitignore` (inside a git repository),
  `.ignore`, `.rgignore`, `.git/info/exclude` and the global git excludes
  file apply, including those of the directories above PATH; hidden names
  are skipped unless an ignore file whitelists them; symlinks are not
  followed. `.fmgrep` is never read;
- a file starting with a UTF-16LE or UTF-16BE BOM is read as the UTF-8
  that rg decodes it to; a document is that text, else the file's bytes;
- binary files are skipped, with one summary line on stderr (`-v` lists
  them): a document holding a NUL byte anywhere, and no other. rg reads a
  file in 64 KiB parts and stops at the first NUL: it still prints the
  matches of the parts before the part that holds it (and warns), but
  `-c` prints nothing for such a file;
- a file whose size or text is over 2^31-2 bytes (docfm's bound less a
  separator) is skipped, with a warning;
- paths are stored as UTF-8, with `/` separators; a non-UTF-8 name is
  converted lossily.

## Staleness

A files-layout index answers over the tree as it is now. Before the first
answer, a load stats every document against its `(size, mtime)` stamp
(the stat pass):

- a changed file is scanned in full by every search, so answers equal a
  fresh index of the current tree;
- a missing or unreadable file, or one the walk would now skip, is
  excluded, with one warning per process;
- a file the walk's rules find that the index does not list is added:
  scanned in full and printed in path order among the indexed files, with
  no warning; one that cannot be read, or is over 2 GiB (the bound the
  index applies), is left out with one `warning: skipping PATH: why` per
  process, as an indexed file that cannot be read is; a directory it
  cannot list is named by one `warning: cannot list DIR: why; files under
  it may be missing from the answer` per process, and what is new under
  it is not searched. Both warnings cover the whole tree, whatever the
  PATH or `-g` of the search. The load stats the directories in
  `dirs.stamps`, lists only those whose stamp moved, and walks new
  directories below them in full;
- a file the walk skipped as non-text is sniffed again whenever its
  directory is listed: one rewritten in place as text is found once its
  directory's stamp moves, or when watchman reports it as changed;
- when an ignore file in `ignores.stamps` changes, or one appears in a
  listed directory, the load walks the directory it governs in full (the
  root for those above it): an indexed file the rules now skip is excluded
  with no warning, and a file they now allow is added. This repeats at
  every load until the next `index`, and in a served query that watchman
  tells of the change. Such a load prints one line on stderr per process,
  with the number of ignore files new, edited or deleted since the index,
  for example `warning: 2 ignore files changed since the index; each
  search reads their directories again (re-run index to make searches
  fast again)`; a server that asks watchman before each query says `each
  query` instead. Without `dirs.stamps`, every load walks the whole tree,
  and prints no such line.

`serve` asks watchman before each query (see Watchman below). With
`--no-watch`, for a tree that does not change, it contacts no watchman:
it runs the stat pass at its start, reads and saves no record, misses
files added after it is ready, and sees a changed file only when a query
reads it.
On a filesystem with 1-second mtimes, a same-size edit within that second
goes unnoticed.
The directory check relies on the filesystem updating a directory's mtime
when an entry is created, removed or renamed, as POSIX requires; on one
that does not, delete `dirs.stamps` to make every load walk the tree.
Re-index after many edits.

On a tree of 50,000 files or more, a search asks watchman instead (see
Watchman below). Below that, the stat pass is cheaper and a search never
asks watchman. `serve` asks it at any size, unless `--no-watch` is given.

A `--store-docs` index never reads the tree: it answers as of index time,
and edits, new files and deletions show up only after the next `index`;
`serve` neither stats the tree nor asks watchman. Written with `--output`, it has
no tree: a PATH is refused and the cwd does not narrow the search.

## Watchman

`index` takes no token and writes no record. Once its walk has listed
50,000 files or more, before it reads them, it finds the daemon and asks
it to watch the tree when no watch covers it, as a search does (below),
and waits at most 100 ms for the reply; watchman then crawls the tree
while `index` reads the files and builds.
A search of a files-layout index of 50,000 documents or more
keeps a record between searches, in the user's cache directory
(`$XDG_CACHE_HOME/fmgrep`, else `~/.cache/fmgrep`): one file for each tree,
`<tree name>-<16 hex digits>.bin`, which holds all that the searches of the
tree keep. A search never writes into the index directory. The file is
binary: the magic `fmcache\0`, a little-endian `u32` version (`1`), the
canonical tree, the fields below, and an FNV-1a checksum of all of it.

| field | holds |
|---|---|
| `inputs` | of each record of `commits`, what its baseline rests on (a record has its own, written first): a search through a server only: `git`, the paths in the checkout's git directory that decide what git status says and the config files that git reads (system, global, the repository's and the worktree's, those that `include.path` and `includeIf` name and the system file that `git var GIT_CONFIG_SYSTEM` names, also when missing or empty, the system attributes file that `git var GIT_ATTR_SYSTEM` names, and the `core.excludesFile` and `core.attributesFile` they set); `stamps`, the `[path, [size, mtime_ns]]` (or `null`) of those and of the global git config, ignore and attributes files and the `.ignore` and `.rgignore` files above the checkout; and `env`, the `[name, value]` (or `[name, null]` when unset) of the variables that choose those files: `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL`, `HOME`, `XDG_CONFIG_HOME`, `GIT_ATTR_NOSYSTEM` and `GIT_ATTR_SOURCE`; and, of a checkout, `index` (the path of git's index), `moves` (the paths of HEAD, the packed refs and the ref HEAD is on, and `reftable/tables.list` in a reftable repository, of the worktree and of the common git directory, which may move with no new ask), `entries`, a digest (FNV-1a, 16 hex digits) of the tag, mode and path of each entry of `git ls-files -s -v`, and of the blob of each `.gitattributes`, `settings`, a digest (FNV-1a, 16 hex digits) of what `git config --list --show-origin -z` printed, and `prune`, up to 64 watchman glob terms translated from the checkout's ignore files (`.gitignore`, `.ignore`, `.rgignore`, `.git/info/exclude`, and the global git excludes file), absent when a `!` negation appears in an ignore file that is read, an ignore file cannot be read, or more than 64 terms apply |
| `commits` | at most eight records of a checkout, newest first: the served commit (the full git id), the `inputs` above, the `token`, `at` (when the token was taken, in seconds since the epoch) and the `baseline` (below) |
| `indexes` | at most two records of a local index: its canonical directory, the manifest's `index_started_ns`, so that a rebuilt index does not use the record, the `token`, `at` and the `baseline` |
| `pins` | for each server address, the served commit of its last status (below) |
| `said` | the commit and the reason of the warning that the last search said (below) |

A `token` is `sock`, `watch`, `relative` and `clock`: a watchman clock of the watch on the tree, and the daemon's socket. A `baseline` is the paths that may differ from the index, ascending; for an index it is absent when more than an eighth of the documents (at least 64) do.

A search through a server from a git checkout keeps a record too, at any
checkout size, in the same file: one per served commit, the last eight, so
that searches through servers of several commits each keep a record. A
record keeps the inputs it rests on, so a search through one server never
ends the record of another; a stamped file that changed (`.git/info/exclude`,
a config file) is seen by each server in its own search. Its
`baseline` is the skip list: what `git status` (and `git diff-tree`, when
HEAD moved) found to differ
from the served commit. A later search takes a new token, asks watchman what changed since the old
one (filtering out paths matching `prune` case-sensitively while keeping
ignore files reported, and refreshing `prune` when an ignore file
changes), adds those paths to the baseline, and runs no git. It asks git again, and writes a new baseline, when there is
no record, when watchman cannot answer since the token (a restart,
another daemon), when a stamped input moved, when a variable of `env` has
another value, when a `.gitattributes` changed, or when more than 10,000
paths would be listed. A move of HEAD, of the ref it is on, of the packed
refs or of the index is not an input of that kind: the skip list only has
to hold the files that differ from the served commit, and watchman names
each file that git writes. When only a ref or the packed refs moved, the
search refreshes the stamps and runs no git. When HEAD itself moved (a
checkout, a rebase), git lists its settings once, as `includeIf
"onbranch:..."` can change them with no file changed: settings other
than the record's make it ask git. A reftable repository never rewrites
HEAD, so there a move of a `reftable/tables.list` counts as a move of
HEAD, and a commit lists the settings too. When the index moved, it reads
the index file once (no git run): the same `entries` as in the record means no
ask; other entries are checked for what git would convert, and for a
hidden entry or a submodule; only those make it ask git, which then
refuses. With `GIT_ATTR_SOURCE` set, a move of HEAD, a ref or a ref table asks too,
as attributes follow HEAD. Git lists its settings before and after it runs
for a new baseline; when the two lists differ, the search saves no
record, and the next one asks git again. Without watchman it asks git
on every search and saves no record. It says so on stderr once for each
reason and served commit, and keeps a note of what it said in the cache
file (`said`). `FMGREP_VERBOSE=1` says it every time. The
note goes once watchman answers, so the line comes again when it cannot;
a note that cannot be written is not kept, and the next search says it
again.

A search that is about to ask git takes a lock first: an advisory `flock`
on the cache file's name with `.lock` added (`<tree name>-<16 hex digits>.bin.lock`,
never removed; the kernel lets go of the lock when the search ends, crashed
or not). Searches started together in one checkout thus ask git once: the
others wait up to 2 s (blocked in `flock`, not polling), then read the record again and go on with watchman;
only the one that asked prints the warning.
A search that cannot open or lock the file, or that waited 2 s, asks git
as it would without a lock; `FMGREP_VERBOSE=1` says so in a note.

Such a search also keeps a **pin** for each server address (up to 8, in
the cache file): the served commit of the server's last `status`, so that
a later search sends its pinned query with no `status` first
([protocol.md](protocol.md#from-a-checkout)). A `status` that reports no
served commit, or one that is not a full git id, removes the pin.

A cache file that cannot be read, is cut or changed (its checksum differs),
was written by another fmgrep version (0.2.0 wrote `*.json`, `*.pin` and
`*.said` files, which are never read, nor removed: delete them), or was
written for another tree, is not an error: it is as if there were none,
but a search through a server names the file and why in a warning.
The search asks git, or checks every file, as it does without one, says so
on stderr when it did, and writes the file anew. A pin or a record absent
from a good file is the same.

A **token** is a watchman clock synced within 100 ms, kept only when it
is a later tick than a clock read just before it, which is not synced.
The question after it, to the same watch, does not sync again. A clock
answered during a crawl, its tail included, is the crawl's tick, which
files changed then get too, so `since` it misses them; such clocks share
the tick, and a watch still crawling gives no token. A watch whose
`ignore_dirs` reach into the tree, or above it, gives no token.

The token comes from the watch on the tree or on a directory above it.
Where no watch covers the tree, the search asks watchman to watch it
(`watch-project`). Watchman answers that only once its crawl of the tree
ends, so the search stops waiting at its 100 ms limit; the watch stays,
and watchman goes on crawling. That search checks every file and says
`fmgrep asked watchman to watch /src; later searches ask it once its
crawl ends`; each search during the crawl says `watchman is still
crawling /src`. A search with a record whose watch was removed asks for
it again in the same way.

**A search cannot use a record** when there is none yet, when it was
written for another index build, when `WATCHMAN_SOCK` is set to another
socket than the one it stores, when no watchman daemon answers on that
socket, or when watchman reports that it restarted, removed and added the
watch again, or forgot deleted files since the record's token.
Such a search finds the daemon from `WATCHMAN_SOCK`, else by running
`watchman get-sockname` within 500 ms: when no daemon runs, watchman's
client starts one and answers once it listens. Where `WATCHMAN_SOCK` is
set, fmgrep starts no daemon. The search then takes a token (or keeps the
one it just took from the record's daemon), checks every file (the stat
pass), and says so once on stderr, with the reason: `warning: checked
every file once (no record of an earlier search); later searches ask
watchman`.

**With a record it can use**, a search takes a newer token from the
daemon on the socket the record stores, then asks it what changed since
the record's token (the token question), within 100 ms for both. It
re-checks the paths that watchman reports as changed plus the baseline,
and skips the stat pass and the directory check: a reported file is
statted, and a reported directory and the parent of any other reported
path are listed again one level (a recorded subdirectory whose stamp
moved is listed in turn, a new one is walked). A reported directory that
the index did not record, or a path under one, makes the search walk the
topmost such directory in full, with the ignore files in it. Of the
ignore files in `ignores.stamps` the search stats those outside the tree,
those in its root, every `.git/info/exclude`, the symlinks and the racy
ones, which watchman does not report or which never match, and the others when
watchman reports them or the baseline names them. When watchman reports
nothing and the baseline is empty, that is all the search stats: it reads no
directory stamp and no path of the manifest.

After it answers, a search saves its token and what differs now as the new
baseline: the stale and gone files, each added file, or its topmost
directory the index did not record, and each ignore file the index did not
record, and each recorded ignore file that was edited or deleted since the
index, until it is put back (its size and mtime equal the recorded ones), so
that later searches walk its directory again and print the warning above.
The write is a rename, so two searches at once leave one whole record. A search that learned nothing new (the same baseline, inputs, daemon and watch) writes nothing, as does `fmgrep status`, unless the file keeps as many records as it can (eight served commits, two indexes) and the search's record is not the newest: it is then written to come first, so that the next new record does not end it. When nothing is written, the saved token stays, and the next search asks watchman since it. A token is replaced once it is an hour old, well inside the 12 hours after which watchman forgets what changed, and when the daemon restarted or the tree was watched again.

Without `--no-watch`, `serve` reads the record once, at its start, as a
search does, whatever the size of the tree. Before each query it takes
a newer token and asks
watchman what changed since the token of the query before, and
re-checks the paths that watchman reports as changed. It keeps its
tokens in memory and saves the record once, after its first query with
a token. When watchman cannot answer for a query, that query checks
every file, as a new load would, and the server says why on stderr each
time the reason changes; `note: each query re-checks only what watchman
reports again` follows once watchman answers. The server's lines speak
of its next query, not of later searches: `warning: checked every file
once (no record of an earlier search); the next query asks watchman`.

A server that cannot use watchman at all exits 2 before its readiness
line, unless `--no-watch` is given: when watchman is not installed, when
`WATCHMAN_SOCK` names a socket where no daemon answers, when the tree is
on a network filesystem or `/proc/self/mountinfo` cannot be read, when
watchman's `ignore_dirs` hide part of the tree or watchman refuses to
watch it, or when the index has no `dirs.stamps`:

    error: cannot use watchman for /src (cannot run watchman (No such file or directory (os error 2)); install watchman); `fmgrep serve` asks it before each query (pass --no-watch to serve a tree that does not change)

A `--store-docs` index never needs watchman. A late daemon (one that
hangs, or reads the tree) does not stop the server, at its start or
later: the queries check every file until watchman answers, and the
server keeps its last token, or at its start the record's token, since
the stat pass runs after it was taken. A daemon gone from its socket, a
restart or a removed watch makes the server take a new token.

On Linux the ask made each served query 1.1 to 3.2 ms slower (p50,
measured on trees of 161 to 1.25 M files): a query that took 0.4 ms took
2.1 ms. On linux, chromium and aosp the question to watchman took 1.1 to
1.2 ms, and the re-check of what it reports 0.4 to 1.5 ms. Those figures
were measured with three synced calls per ask and not measured again; the
ask now makes fewer, and is expected to cost about 0.7 ms less. In a git
checkout watchman reports `.git` at every query, because its sync cookie
changes that directory's mtime, so every query re-checks it. On macOS
a synced call waits for FSEvents. The ask makes one, the token's clock,
and takes about 9 ms on a tree of 60,000 files; a loaded Mac can pass the
100 ms limit, and that query checks every file. Serve a tree that does
not change with `--no-watch`, which asks watchman nothing.

When watchman cannot answer, the search checks every file and prints one
line on stderr per process that says why and what to do; stdout does not
change:

- `warning: watchman cannot say what changed (<why>); checked every file`,
  where `<why>` is one of: `fmgrep asked watchman to watch /src; later
  searches ask it once its crawl ends`, `watchman is still crawling
  /src`, `cannot run watchman (<error>); install watchman`, `watchman
  get-sockname did not answer within 500 ms`, `watchman get-sockname
  failed (<exit status>)`, `no watchman daemon answers on <socket>
  (<error>)` (the socket in `WATCHMAN_SOCK`),
  `watchman did not answer within 100 ms`, `watchman's ignore_dirs hide
  part of /src`, `/src is on nfs4, a network or shared filesystem:
  watchman does not see changes made there from other machines`,
  `cannot read /proc/self/mountinfo to tell the tree's filesystem
  (<error>)`, `the index has no dirs.stamps; re-run index`, `cannot
  resolve /src (<error>)`, or
  `watchman: <its own error>`. A late answer is never used; the record is
  kept, with a newer token when one was taken.
- `warning: more than <n> paths may differ from the index; checked every file (re-run index)`:
  re-checking them would cost more than the stat pass (about 7 us a path
  against 1 us a file). The record then holds no baseline, and each
  search checks every file, until no more than that many differ again
  (then the record holds a baseline again) or the next `index`.
- `warning: more than <n> paths changed since the last query; checked
  every file`: the same limit, for one served query.
- `warning: cannot save <record> (<error>); the next search checks again`.

An edit made while a directory above the root is renamed away and back,
and a hard-linked file edited outside the root, are missed by watchman.

On a network or shared filesystem (NFS, SMB, 9p, Ceph, AFS, Lustre, GPFS
or virtiofs, as `/proc/self/mountinfo` says) watchman sees only the changes
made from this machine, so a token would miss a file changed from
another one. There `index` asks for no watch, and a search takes no
token and saves no record: every search checks every file and prints
the `watchman cannot say what changed` line. The same holds when
`/proc/self/mountinfo` cannot be read (no `/proc` in a container or a
sandbox, for example): the type is then unknown, and fmgrep takes it as
a network filesystem. This check is made on Linux only; elsewhere the
type of the filesystem is not read.

## Shards

Documents are cut into shards greedily, whole documents only, in id order.
Each document costs its length plus one NUL separator, an empty file as
well: it is a document of no bytes, so a shard's documents are numbered
as the ids of its range. A shard closes when the next document would take
it past `FMGREP_SHARD_BYTES` (default 100 MiB), and a document over the
cap forms its own shard. Labels are `shard-%08d-%08d.bin`, over the id
range `start..end`. A search re-derives the plan from the labels and the
number of documents, never from the environment. A shard text over 2^31-1
bytes (docfm's bound) is refused before construction. A shard that
indexes another number of documents than its label says, as a 0.2.0 shard
does when the index holds an empty file, is refused, and the error says
to re-run `fmgrep index`.

A search opens the shards that hold the files it keeps: all of them from
the root, otherwise those of the folders of the PATHs, the cwd and a
glob's literal folder prefix (a glob with none opens every shard). A
damaged shard it leaves closed does not fail it. `fmgrep serve` and
`fmgrep status --verify` open every shard.

## blobs.shard

The blobs, in shard order, with no separators; `blob_lens` slices them.
Each blob's length is a multiple of 16 KiB, so every blob starts
page-aligned. The file is mapped at load and used in place, never decoded.

Blob version 8, little-endian. The code-side contract is the table in
`crates/docfm/src/layout.rs`, with `src/wavelet.rs`, `src/wavelet/digits.rs`
and `src/marks.rs` of `crates/docfm-bits` for the structures it holds.

| section | holds |
|---|---|
| header, 2368 bytes | magic `DOCFM\0\x08\0`; text bytes `n`; sentinel row; sampling gaps `min` 4, `max` 8, `ws` 32 and walk bound 31; alphabet bitmap and size; digits per block (256); `c` (first row per byte code); where each code starts below the last level; `num_docs`, `num_samples`; digit starts and payload bytes per level; bits per digit (4) |
| levels | one per 4-bit digit of the codes (2 for more than 16 distinct bytes), each 64-byte aligned: per 16384 digits a u32 payload offset and a u32 count per digit; per 256-digit block a u16 kind and payload offset and a u16 count per digit from its super; then the payloads: none for a block of one digit, plain digits, or runs (a digit and an Elias-gamma length each) |
| marks | the sampled rows as Elias-Fano: their low bits packed, their high bits in unary, a u32 position per 64th zero |
| samples | document id per sampled row, in row order, packed in `ceil(log2 num_docs)` bits (at least 1) |

A row is sampled iff its text position starts a document, or starts a
word, subword or line at least 4 bytes past the previous sample, or is 8
bytes past it (32 on whitespace). A locate walks LF to the nearest sampled
row, in at most 31 steps, without leaving its document. Opening a blob
checks its header and that its sections fit, and reads none of them:
the cost does not grow with the blob. `fmgrep index` and
`fmgrep status --verify` also check each level's zeros against its ones,
each code's total, the marks total and the sentinel row's sample: not
every block, so damage elsewhere can pass them. A blob that passes the open
but is damaged in its data can miscount, and can fail a search with
`corrupt docfm blob` (exit 2, never a panic); it never reads out of bounds.

## docs.stamps

`8 x num_docs` bytes: the mtime of each document at index time, as a
little-endian i64 in nanoseconds since the epoch, by id. Then 16 bytes per
document read from UTF-16, ascending by id: its id and its file length, as
little-endian u64s. With the length of the document, or that file length, it forms the
`(size, mtime)` stamp that a load checks every file against. Any other
size, order or id is refused with exit 2.

## dirs.stamps

Optional: an index without it walks the whole tree for added files at
every load. A table that a load maps and reads one row at a time, all
integers little-endian:

| bytes | holds |
|---|---|
| 8 | magic `fmdirs\0\x02` |
| 8 | `rows`, u64 |
| 20 each | per directory: `len` u64, the size; `mtime_ns` i64, nanoseconds since the epoch; `parent` u32, the row of its parent (`u32::MAX` for the root) |
| 8 each | per directory, the end of its path in the text, u64 |
| | the paths, concatenated, UTF-8, `/`-separated |

Rows ascend by path and the parent of a row comes before it. The first
row is the root, the empty path. Each directory is
stamped before it is listed, so any later change to its entries moves its
stamp. The stamp `len = u64::MAX, mtime_ns = i64::MIN` matches no stat, so
its directory is listed at every load. It is written for a directory
stamped within 2 s of the index start (a change in the same timestamp tick
would not move it; writing `.fmgrep` makes the root of a default index
one), one that could not be statted, and a path that collides once decoded
lossily, which is written once.

Opening checks the header, the exact size and the root row, in constant
time; a path or a parent is checked when it is read, so a damaged row
fails the reads that touch it and no others. A search whose read fails
stops with exit 2 and an error that names the file and says to re-run
`index`, as for a damaged `manifest.bin`; it does not walk the tree
instead.

A file with another magic or version, as one written by an earlier build,
is ignored, as if absent: the tree is walked, and a search that asks
watchman says `the index has no dirs.stamps; re-run index`. One with the
right magic whose size, header or root contradicts it is refused with exit
2, like a damaged `docs.stamps`; so is a damaged row. A
`docs.skipped` left by an older `fmgrep` is ignored.

## ignores.stamps

Optional, with `dirs.stamps`: without it, every load walks the whole tree.
Magic `fmigns\0\x02`, then `rows` and `always`, u64s (the first `always`
rows are the always-checked run), then the rows (`len` and `mtime_ns`, 16
bytes each), the u64 ends and the paths, as in `dirs.stamps`. The rows are
every `.gitignore`, `.ignore`, `.rgignore` and
`.git/info/exclude` in a walked directory, stamped before it is read; the
same four of the root and of each directory above it, prefixed `../` once
per level, but a `.gitignore` and a `.git/info/exclude` above the top of
the repository that holds the root (the nearest directory with a `.git` or
a `.jj`) are left out, as rg does not read them; and the global git
excludes file, by absolute path. The stamp
`len = u64::MAX, mtime_ns = i64::MAX` records an absent file; the other
sentinel and the 2 s rule are those of `dirs.stamps`. An ignore file
stamped within 2 s of the index start has its directory walked again at
every load, but is not counted as changed: no warning, and `status` does
not list it.

Two runs of rows, each ascending by path: first the rows that a search
checks whether or not watchman reports them (those outside the tree, in its
root, every `.git/info/exclude`, the symlinks, a global excludes file given as a
relative path (`conf/ignore`) and the racy ones), then the other ignore
files in the tree, which a search that asks watchman checks when it is
told they changed.

## docs.shard

The documents concatenated, by id, with no separators; `doc_ends` slices
them. They are stored as indexed: UTF-8 BOMs included, UTF-16 decoded.

## Served commit

A `--store-docs` index records `commit` when its stored documents are,
byte for byte, the files of one git commit, as a checkout of that commit
would index them. That commit is the served commit: a client in another
checkout of the repository can find, with git, the files where it
differs, and search those itself. The index runs git (with the
repository variables of its environment removed, no optional locks, no
replace refs and no fetch) and records HEAD only when all of these hold:

1. the indexed folder is the top of its work tree (found from the files, as
   `git rev-parse --show-toplevel` does);
2. `git status --porcelain=v2 --untracked-files=no
   --ignore-submodules=none` shows no change, before the walk and after
   the build, with the same HEAD. Nothing else about the checkout's folders
   is compared: a watchman cookie, an untracked file or an empty folder made
   after the walk does not matter, because item 4 compares the index with
   HEAD's tree alone;
3. no entry of the index (`git ls-files -v` lists the same) is skip-worktree or assume-unchanged:
   git status does not see such a file, and a sparse checkout leaves it
   out of the tree, so the index would lack it;
4. every indexed file is a regular file (mode 100644 or 100755) of
   HEAD's tree, `git ls-tree -r HEAD`, and no entry is a submodule (mode
   160000). The walk indexed exactly the regular files of HEAD that HEAD's
   own rules keep: the hidden-file rule and the ignore files of the tree,
   their blobs written into a scratch folder (with a folder for each `.jj`
   path of HEAD, which the walk treats as a repository top) and read as the
   walk reads them, apart from files left out as binary or too large (item 6).
   A symlink used as an ignore file or a `.jj` marker in a folder the walk
   enters prevents recording a commit because its target can differ between
   checkouts; in a hidden or ignored folder, which the walk never enters, it
   does not. A file the rules
   keep and the index lacks (moved away from the walk and
   put back, hidden by an untracked ignore file or a nested `.git` made
   meanwhile) or an indexed file they ignore (a tracked file added by
   force) records no commit. The scratch folder is made in the index's own
   folder: an index on a volume whose case rules differ from the checkout's
   records no commit for a checkout holding two ignore files whose paths differ
   only in case;
5. every ignore file that the walk read below the top is a file of that
   tree, every ignore file of that tree in a folder the walk enters holds its
   blob's bytes (those the walk read are unchanged since it read them), and
   those outside the tree change the walk's verdict on no file of that
   tree. Those are the `.ignore` and `.rgignore` files of the ancestors
   (a `.gitignore` above the checkout is no rule for it: rg and git stop
   reading it at the top of a repository), the global excludes file, and
   the checkout's `info/exclude`, where git puts it
   (a linked worktree shares its repository's). A checkout of the commit
   elsewhere would not have them, so they may hold patterns, but none that
   hides a file of the tree (one that a tracked `.gitignore` ignores stays
   tracked, and a pattern there hides it from the walk all the same) or
   re-includes one that the tracked rules ignore. A global or
   `info/exclude` negation cannot beat a tracked `.gitignore`; an ancestor's
   `.ignore` can. A pattern that matches nothing, or only files that git
   does not track, changes nothing. When some file of the tree is
   affected, the reason is `the ignore file <file> outside the checkout
   hides <path>` (or `re-includes <path>`). The check compares, in the
   process and with no git command, the walk's rules and those of the
   checkout alone for each file of the tree, and only when one of those
   files holds a pattern;
6. each stored document equals the text of its blob in that tree, read
   with one `git cat-file --batch` and decoded as the index decodes a
   file, and each file of the tree that the walk left out as binary or
   too large would be left out as its blob too. A file that git converts
   on checkout (line endings, a filter) differs here, though git status
   shows no change, except a file with `eol=crlf` (and `text`, or `text=auto`
   where git converts the blob) from a `.gitattributes` file of HEAD alone,
   no other converting attribute, and none in `info/attributes`: it
   equals its blob with each LF that no CR precedes turned into CRLF; a
   file left with LF where HEAD's attributes make git write CRLF
   (`eol=crlf` unless `-text`, or `-crlf` with no `text` value; committed,
   never checked out again) is not the file of a clone, and records no commit. That
   costs one `git check-attr --source HEAD` (git 2.40) per such repository:
   with an older git, or an attribute in `info/attributes` that can convert a
   file (not `diff=cpp`; a macro of HEAD's `.gitattributes` can), a repository whose
   attributes say `eol=crlf` records no commit.

The build then prints `note: the index holds commit <id>`; otherwise
`note: the index records no served commit (<why>)`, and the manifest has
no `commit` and keeps the same `<why>` as `why_no_commit`. An index
without `--store-docs` never runs git.

With `--require-served-commit`, a build that would record no commit
fails instead. It prints `error: the index cannot record its served
commit: <why>`, with the reason that the note would give, and exits 2.
The checks that need no walk run first, before the index reads a file:
check 1, git status before the walk, check 3, the submodule check of 4,
and the ignore files outside the tree of 5. A failure there writes
nothing. A failure of a later check removes the index it built, as any
failed build does. `index` never writes over an existing output, so an
older index there stays. Build a server's index with this flag when
every client must be able to search its own changes. The flag needs
`--store-docs`.

## Determinism

The same tree, the same ignore files outside it (see Documents) and `FMGREP_SHARD_BYTES` give the same `blobs.shard` and
`docs.shard` bytes, whatever the thread counts. `docs.stamps`,
`dirs.stamps` and `ignores.stamps` follow the mtimes. Only
`build_time_us` and `index_started_ns` differ in `manifest.bin`, besides
`corpus_root` when the tree moves.
