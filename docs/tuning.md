# Tuning

Every `FMGREP_*` environment variable, and rayon's `RAYON_NUM_THREADS`,
with its default and what it trades.

No variable changes an answer, except `FMGREP_SERVER`, which chooses the
server that answers a search; only `FMGREP_SHARD_BYTES` changes the
blobs.

Value grammar: a byte size is `<n>`, `<n>KB`, `<n>MB` or `<n>GB` over
zero, in 1024-based units; a count is an integer of `0` or more. Unset or
empty is the default, and any other value that does not parse is an error.

## Index (public)

| variable | default | trades |
|---|---|---|
| `FMGREP_SHARD_BYTES` | `100MB` | Text per shard. A term probes every shard its PATHs, globs and cwd leave, so small shards add per-term work; large ones build slower in more memory. 100 MiB keeps a 90 MB tree in one shard. |
| `FMGREP_VERBOSE` | `0`; a count | `1`, as `index -v`: lists each skipped binary file, `serve` prints the read and locate costs it measured, a search that a local index answers ends with its [spans](#spans) on stderr, and a search through a server from a checkout notes whether it asked the server for its status and why, and where its local changes came from (watchman or git), the sizes of its skip list and of the files it searches itself, the served commit and the record. `2`: a search also prints its plan on stderr (each leaf's probe, what decided it and the costs; a served search on the server's). |

## Index (developer)

| variable | default | trades |
|---|---|---|
| `FMGREP_BUILD_BYTES` | half of physical memory, else `8GB` | The build's memory budget. Shards built at once are this over `8 x FMGREP_SHARD_BYTES` (a shard needs about 8 bytes per text byte while it builds), at most the build pool size: build wall against peak memory. |
| `RAYON_NUM_THREADS` | machine parallelism | Sets the size of the Rayon pool used for builds, shard probes and `docs.shard` fetches. A positive value also caps three separate pools. Files-layout fetches use up to 4 threads and index-time reads use up to 8, both limited by available CPUs. Stat passes use up to 16. With 1, document reads and stat passes run on their calling thread. |

## Search

| variable | default | trades |
|---|---|---|
| `FMGREP_SERVER` | unset | `HOST:PORT` of a `fmgrep serve`. A search with no `--server` and no `--index` goes there when no `.fmgrep` is found by walking up from the cwd. A `.fmgrep` found wins: a local index directory answers with a warning that starts `Using local index`, and a witness file sends the search to the server it names (warning when its address differs). `--shutdown` needs `--server`; `fmgrep status` reads it as a search does. Empty is unset. |

A search asks watchman what changed when the tree holds
50,000 files or more, starting the daemon and adding the watch when they
are missing, and says on stderr when watchman cannot answer; watchman's
own `WATCHMAN_SOCK` names its socket. In a git checkout searching
through a server, watchman's change queries leave out paths below
directories ignored by the checkout's ignore files (`out/`, `target/`;
up to 64 terms, and none when a `!` negation appears in an ignore
file that is read) while still reporting the ignore files themselves.
To keep fmgrep from watchman, set `WATCHMAN_SOCK` to a path where no
daemon listens: fmgrep then starts no daemon, asks for no watch, uses no
record of an earlier search and checks every file. `fmgrep serve` then
refuses to start, unless given `--no-watch`. See
[index-format.md](index-format.md#watchman).

## Logging queries

`fmgrep serve --log-queries` prints one JSON line on stderr for each
request the server answers, when the answer ends. Other stderr lines
(warnings) do not start with `{`. Nothing is printed without the flag.

```json
{"ts":"2026-11-27T14:30:37.804Z","peer":"127.0.0.1:60671","method":"query","query":{"terms":["printk"],"mode":"lines","stats":true,"stream":true},"outcome":"ok","files_searched":3,"bytes_searched":62,"files_with_matches":2,"matches":3,"matched_lines":2,"search_us":253,"bytes_sent":422,"total_us":451}
```

- `ts`: UTC, when the request was read. `peer`: the client's address
  (absent under `--stdio`). `method`: the method as sent (`status`,
  `query`, `shutdown`, ...), absent when the request was unreadable.
- `query`: the params of a query as the client sent them, with a `skip` list
  shown as its length.
- `outcome`: `ok` or `error`. An error has `error.message`, and
  `error.code` unless the client hung up before the answer was written.
- `matches` and `files_with_matches`: the search's own totals. `matches`
  is exact only with `--stats`, JSON output, `--count-matches` or `-o`;
  in other modes a search stops counting a line or a file at its first
  match, so it can be low.
  `matched_lines`, `files_searched` and `bytes_searched` come only with
  `--stats` or JSON matches, where the search counts them, and
  `files_searched` is then the files the filters keep.
- `search_us`: the search itself. `total_us`: from the request read to
  the last byte written. Both in microseconds. `bytes_sent`: bytes
  written to the client, frames and response.

The lines hold the patterns and paths people search for: treat the log as
private.

## Spans

Under `FMGREP_VERBOSE=1` a search that a local index answers ends with
a tree of its spans on stderr, after its output. That includes a search
with `--server` or `FMGREP_SERVER` that a local index answers: on
stderr its warning that starts `Using local index` comes first, and the
tree last. For a search of 50,000 files or more, read from the files,
when watchman does not answer, the tree has this shape (each time, in
ms with two decimals, is shown here as `t`):

```text
note: span                 thread  start ms  took ms
note: search                    0         t        t
note:   manifest                0         t        t
note:   load                    0         t        t
note:     open                  0         t        t
note:     index                 0         t        t
note:     check                 1         t        t
note:       watchman            1         t        t
note:       stat                1         t        t
note:       discovery           2         t        t
note:     wait                  0         t        t
note:   query                   0         t        t
note:   save                    0         t        t
note: flush                     0         t        t
note: total                               t
```

Each row is one span: the thread it ran on (0 is the main thread), its
start in ms from the start of the program, and how long it took. A span
is inside the span above it with one less indent. The spans of one
thread under one parent follow each other, so they add up to the parent,
less the code between them. In `search` that code builds the scope of
the PATHs before `load`. After `save`, it checks that some file was in
scope when nothing matched, then writes the end of the output. A span on
another thread runs beside them.
At the top, `search` and `flush` follow each other the same way, and
`flush` ends just before `total`. A row is there only when its code ran:
with `--store-docs`, `check` holds no `watchman`, `stat` or `discovery`, it is empty and on no thread of its own, and there is no `wait`.

| span | what it times |
|---|---|
| `search` | the search of the local index: from the moment the index is found, which is after the argv parse and, when a local index answers in place of `--server` or `FMGREP_SERVER`, after the warning |
| `manifest` | map and decode `manifest.bin`: its header and tables, not its path text |
| `load` | `open`, `index` and `wait` (not with `--store-docs`), then note the files that changed |
| `open` | open the documents and the shard files |
| `index` | load each shard's FM-index |
| `check` | check which files changed, on its own thread (with `--store-docs`, an empty span: nothing changes); in the files layout, first check the UTF-8 of every path |
| `watchman` | ask watchman what changed, and re-check what it names; at 50,000 files or more |
| `stat` | stat every indexed file, when watchman cannot say |
| `discovery` | find the files added since indexing, on its own thread, when watchman cannot say |
| `wait` | after the index load, wait for `check` and `discovery` to end; not there with `--store-docs` |
| `query` | answer the terms and write their matches to the output buffer, which goes to stdout each time it fills |
| `save` | save the watchman token and what differs |
| `flush` | write what the output buffer still holds: all the output with `--approx-counts`, or with `--json` when it prints no matches; other modes write it after `save`, in no span |

`total` is the time from the start of the program to the tree. The
process start and exit are outside it: the wall time of the process
minus `total` is their cost. Finding the index (the walk up from the
cwd, or opening `--index`) happens before the spans are recorded, so it
has no row. Its time is inside `total`, in the gap before `search`: the
`start ms` of `search` is the time before it, the argv parse and finding
the index. The executable does not free the loaded index and documents
at exit: the process reclaims them, and no span times it. A search that fails prints the spans it
opened, before the error. A search that a server answers, `serve`,
`index` and `status` print no spans. Without the variable no span is recorded, and
stdout, stderr and the exit status do not change.