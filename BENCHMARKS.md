# Benchmarks

fmgrep against ripgrep, tgrep and elgrep on three pinned source trees, on a
Linux server.
## Method

Every run is `scripts/bench.sh` ([docs/benchmark.md](docs/benchmark.md)).
Every row searches the checkout itself, one query at a time, and prints
each matching line as `path:line:text`. rg is the reference: a run fails
if fmgrep (served, `--store-docs` or with no server) prints other lines
than rg from a file both searched, by line number; a tgrep or elgrep row
that does is noted under its table with the queries and files.
Files only some rows searched (hidden, symlinked, gitignored, binary) are
listed under the run's results, not failures.

Each query is timed once per run, so a p50 or a mean is over the set's
queries, not over repeats of one query.

- **rg**: one `rg -n --no-heading` process per query.
- **fmgrep**: an index (`index build`, `index size`), one `fmgrep serve
  --no-watch`, a server of a tree that does not change, as a shared server
  of one commit is (`ready`: spawn to its readiness line, the load and its
  [check of the tree](docs/index-format.md#staleness) included), then one
  `fmgrep --server ADDR -n --no-heading` process per query from the corpus
  root, as a user runs it: where the index records a served commit (an index
  built with `--store-docs` from a clean git checkout that git can compare;
  chromium's, with submodules, records none), each query includes the client's
  check of the checkout for local changes, which asks watchman and, without
  it, runs git.
- **fmgrep, no server** (`--rows fmgrep-direct`): the same index, then one
  `fmgrep --index DIR -n --no-heading` process per query from the corpus
  root, as an agent without a server runs it; each process loads the index
  and checks the tree itself, so there is no `ready`, and the footprint
  and RSS are the largest query's. On these three trees the check asks
  watchman what changed since the token in the record that the first
  search left in the cache directory. Before its timed queries the row
  runs `fmgrep status DIR` from the corpus root, which runs that first
  search's check without a query: it checks every file, takes the token
  and saves the record, so the row times only later searches.
- **fmgrep `--store-docs`**: the same over `index --store-docs`, which keeps
  a copy of every file: a printed line is read from the copy, and `serve`
  does not check the tree.
- **tgrep**, when installed: `tgrep index`, one `tgrep serve --no-watch`
  (`ready`: until it reports the tree reconciled), then one
  `tgrep -n --no-heading` client per query. This is Microsoft's tgrep 1.0.8
  (commit `b1d0fc2`), built
  from [github.com/microsoft/tgrep](https://github.com/microsoft/tgrep)
  (`cargo install --locked --git https://github.com/microsoft/tgrep
  tgrep-cli`). See [docs/benchmark.md](docs/benchmark.md#tgrep-optional).
- **elgrep**, when installed: one `eg-indexd`, started and stopped by the
  harness, keeps an index in the row's temporary directory
  (`eg --index-dir`). For the row the harness removes watchman's watch of
  the tree, and puts it back after: watchman writes a cookie file about
  once a minute into a tree it watches, and eg-indexd counts each as a
  change. A probe query waits while it builds the index (`index build`:
  the wait eg reports; `index peak RSS`: the daemon's build process).
  Then the probe runs every 200 ms until 3 in a row are answered from the
  index (`ready`: from the daemon's start until then, so at least `index
  build`, with the probes and the 200 ms pauses between them: 0.4 s
  between the last three). fmgrep's and tgrep's `ready` start after
  their index is built, so elgrep's `ready` minus its `index build` is
  the number to compare with theirs: on aosp 32.00 s, against 1.42 s for
  fmgrep and 34.89 s for tgrep. Then one
  `eg -n --no-heading` process per query reads the index itself, after the
  daemon vouches that the tree has not changed. Every query runs with
  `--debug`, which names any query eg scanned without the index; a note
  under the table counts them. The index answers only on Linux (it needs
  inotify); elsewhere every query is a scan. eg searches a file holding a
  NUL byte up to the NUL where rg skips the file; such a file is listed as
  one rg did not search. This is elgrep 1.0.0, from
  [github.com/eliosai/sngram](https://github.com/eliosai/sngram)
  (`cargo install --locked elgrep --version 1.0.0`). See
  [docs/benchmark.md](docs/benchmark.md#elgrep-optional).

A `-i` query is a literal or an intersection searched case-insensitively:
every row passes `-i` to its tool (`rg -i`, `fmgrep -i`, `tgrep -i`,
`eg -i`), and an intersection runs as under [Intersections](#intersections),
with `-i` on every command. Its terms are ASCII, so that no tool's own
rules for other letters change what a term means. fmgrep and rg fold case
alike (Unicode simple case folding: `k` also matches the Kelvin sign `K`),
so rg checks a `-i` query as it checks the others. No query has a path or
a `-g` filter.

Before its timed queries every row runs the set's first query once as a
warm-up, after `ready` where the row has one: its output is checked, but
it is neither timed nor kept, nor counted in the query footprint or
RSS, so no row times the first query a client sends. The fmgrep row
with no server runs `fmgrep status DIR` instead, as above.
Before the rows, `scripts/bench.sh` has watchman watch the checkout and
waits until watchman has crawled it
([File monitor](docs/benchmark.md#file-monitor)); fmgrep runs with its
defaults. The elgrep row runs without that watch, and on aosp so does the
tgrep row before it.
Latency is spawn to exit, process start-up and printing included. `p50` is
the lower median over the literal, the regex, the intersection or the
`-i` queries, beside their mean; `all` is over every query.
`query footprint` is the peak anonymous memory of the process answering
(the server, or each rg or eg); `query RSS` is its peak resident set,
file-backed pages such as the mapped index included; `index peak RSS` is
the index build's peak resident memory. `load1` is the 1-minute load
average at the row's start and end (the harness marks 4 or more with
`!`). MB and GB are 2^20 and 2^30 bytes.

| corpus | commit | files | text | queries (literal / regex / intersection / -i) |
|---|---|--:|--:|--:|
| linux | `5878583` | 95926 | 1.53 GB | 121 (92 / 13 / 8 / 8) |
| chromium | `e2c5a77` | 460962 | 2.84 GB | 54 (30 / 8 / 8 / 8) |
| aosp | `android-17.0.0_r1` | 1255240 | 17.39 GB | 54 (30 / 8 / 8 / 8) |

aosp is the Android Open Source Project's platform source at release tag
`android-17.0.0_r1`, assembled by the repo tool from the platform
manifest, with the projects of prebuilt binaries left out. `scripts/bench.sh`
never clones it; see [docs/benchmark.md](docs/benchmark.md#aosp).


## Intersections

A query `A AND B` prints the lines matching `A` or `B` in the files that
hold both.

- **fmgrep**: one `fmgrep --server ADDR -n --no-heading --and -e A -e B`
  request; the index gives each side's files and intersects them before any
  file is read.
- **rg**: one pipe, `rg -l --null A | xargs -0 -r rg -l --null B |
  xargs -0 -r rg -n --no-heading -e A -e B`: a pass over the whole tree for
  the first side, then one over the files left per further side.
- **tgrep**: one `tgrep -l` per side, then `tgrep -n --no-heading -e A -e B
  --type-add and:NAME ... -t and` over the base names of the files on every
  list (`-g` and path arguments would bypass its index), keeping the lines
  of those files.
- **elgrep**: rg's pipe with `eg`, `eg -l --null A | xargs -0 -r eg -l
  --null B | xargs -0 -r eg -n --no-heading -e A -e B`. eg answers file
  arguments from the same index, restricted to those files, and has no AND
  of its own.

### Hardware and version numbers

AWS i4i.4xlarge spot instance (16 vCPUs, Intel Xeon Platinum 8375C at 2.90
GHz, 123 GiB, local NVMe formatted ext4), Ubuntu 24.04, kernel 7.0 with its
default inotify limits. fmgrep 0.3.0 (release build of `5c884e6`, tag
`v0.3.0`, timed with a benchmark tool that does not wait for the
memory sampler, with the command line of
rg: one PATTERN, a regex by default, `-F` for a literal, `-e` for several),
ripgrep 15.2.0, tgrep 1.0.8, elgrep 1.0.0, watchman v2026.11.09.00 (the
prebuilt release). Every row of
the three tables comes from one run of `scripts/bench.sh` per tree, all on
one instance, measured 2026-12-20 (UTC), searching the checkout in place.
The page cache was dropped before each tree and the tree read once.
[scripts/ec2-bench.sh](scripts/ec2-bench.sh) runs the benchmark on such
an instance.

### Results

### linux

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 113 ms | 114 ms | 115 ms | 117 ms | 120 ms | 231 ms | 132 ms | 181 ms | 114 ms | 126 ms | 9.83 MB | 15.45 MB | - | 1.52->3.84 |
| fmgrep | 17.43 s | 1.11 GB | 100 ms | 4.29 ms | 5.18 ms | 8.71 ms | 14.7 ms | 7.00 ms | 10.9 ms | 16.8 ms | 19.3 ms | 5.05 ms | 7.52 ms | 200.66 MB | 1.29 GB | 6.92 GB | 3.84->6.33! |
| fmgrep `--store-docs` | 26.49 s | 2.64 GB | 5.73 ms | 3.75 ms | 4.47 ms | 6.82 ms | 10.9 ms | 5.83 ms | 9.57 ms | 12.7 ms | 13.5 ms | 4.40 ms | 6.09 ms | 217.66 MB | 1.31 GB | 5.88 GB | 6.33->7.46! |
| fmgrep, no server | 17.26 s | 1.11 GB | - | 8.23 ms | 9.43 ms | 13.6 ms | 20.2 ms | 11.0 ms | 15.1 ms | 22.1 ms | 25.4 ms | 8.93 ms | 12.0 ms | 186.11 MB | 1.01 GB | 7.25 GB | 7.46->10.39! |
| tgrep | 14.16 s | 1.02 GB | 1.81 s | 20.3 ms | 27.0 ms | 40.4 ms | 57.1 ms | 101 ms | 585 ms | 142 ms | 485 ms | 25.3 ms | 97.4 ms | 2.22 GB | 2.27 GB | 292.82 MB | 10.39->7.79! |
| elgrep | 27.86 s | 1.39 GB | 28.28 s | 9.18 ms | 10.3 ms | 23.0 ms | 22.0 ms | 37.9 ms | 1.22 s | 53.9 ms | 916 ms | 10.0 ms | 151 ms | 10.45 MB | 395.34 MB | 6.99 GB | 7.79->7.27! |

tgrep printed the same lines as rg on all 121 queries.

elgrep answered 7 of the 121 queries by scanning: its index refuses a
pattern that selects over 30% of the files.

elgrep differed from rg on 4 intersections, missing lines in files that
hold both sides: `-i static AND devm_platform_ioremap_resource` (47540
lines missed in 1357 files), `-i return AND kvzalloc` (10411 in 132),
`return AND kvzalloc` (421 in 3) and `MARGINING AND PERFCOUNTER` (197 in 1).
Which intersections it misses, and how much, changes from run to run.

### chromium

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 491 ms | 504 ms | 495 ms | 508 ms | 479 ms | 507 ms | 508 ms | 522 ms | 498 ms | 507 ms | 86.31 MB | 91.72 MB | - | 6.61->8.23! |
| fmgrep | 37.83 s | 2.22 GB | 101 ms | 25.4 ms | 51.2 ms | 31.9 ms | 65.7 ms | 4.23 ms | 4.91 ms | 9.86 ms | 15.4 ms | 12.6 ms | 41.2 ms | 219.90 MB | 2.44 GB | 8.60 GB | 8.23->11.37! |
| fmgrep `--store-docs` | 39.60 s | 5.06 GB | 16.1 ms | 16.7 ms | 33.8 ms | 19.5 ms | 41.6 ms | 4.05 ms | 4.45 ms | 8.71 ms | 11.1 ms | 10.2 ms | 27.3 ms | 241.26 MB | 2.46 GB | 8.13 GB | 11.37->11.90! |
| fmgrep, no server | 48.29 s | 2.22 GB | - | 32.1 ms | 60.7 ms | 41.1 ms | 75.2 ms | 8.96 ms | 9.37 ms | 13.0 ms | 20.0 ms | 17.4 ms | 49.2 ms | 142.89 MB | 2.19 GB | 9.49 GB | 11.90->11.42! |
| tgrep | 38.99 s | 2.77 GB | 11.60 s | 191 ms | 430 ms | 493 ms | 846 ms | 160 ms | 389 ms | 141 ms | 572 ms | 200 ms | 507 ms | 6.53 GB | 6.56 GB | 1.04 GB | 11.42->3.80! |
| elgrep | 59.78 s | 3.23 GB | 60.21 s | 46.4 ms | 88.4 ms | 53.4 ms | 134 ms | 188 ms | 1.35 s | 79.2 ms | 873 ms | 58.0 ms | 398 ms | 67.46 MB | 608.09 MB | 15.50 GB | 3.80->6.18! |

tgrep printed the same lines as rg on all 54 queries.

elgrep answered 1 of the 54 queries by scanning: its index refuses a
pattern that selects over 30% of the files. It differed from rg on 8
intersections, missing 2 to 1194 lines each: `std::unique_ptr AND
blink::LocalFrame` (1194 lines in 71 files), `-i DCHECK AND
net::URLRequest` (303 in 18), `std::vector AND net::URLRequest` (276 in
34), `-i std::vector AND net::URLRequest` (276 in 34), `TODO AND
blink::LocalFrame` (256 in 42), `DCHECK AND net::URLRequest` (74 in 9),
`CurrencyExtendedData AND UnitsDisplayNames` (2 in 1) and `-i
CurrencyExtendedData AND UnitsDisplayNames` (2 in 1).

elgrep's index build, 59.78 s, ran without watchman's watch of the tree.
With the watch, a cookie file that watchman wrote into `.git` during the
build made eg-indexd build a second time before it answered, about 9 s
more.

### aosp

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 1.54 s | 1.55 s | 1.56 s | 1.59 s | 1.47 s | 1.47 s | 1.60 s | 1.61 s | 1.54 s | 1.55 s | 310.33 MB | 315.85 MB | - | 6.29->10.65! |
| fmgrep | 188.17 s | 12.02 GB | 1.42 s | 10.2 ms | 31.5 ms | 14.7 ms | 33.5 ms | 13.9 ms | 14.1 ms | 13.4 ms | 31.7 ms | 11.9 ms | 29.2 ms | 692.07 MB | 10.59 GB | 11.55 GB | 10.65->13.58! |
| fmgrep `--store-docs` | 191.04 s | 29.41 GB | 37.8 ms | 8.52 ms | 27.8 ms | 9.33 ms | 32.1 ms | 13.1 ms | 13.2 ms | 12.3 ms | 26.3 ms | 9.50 ms | 26.1 ms | 707.58 MB | 10.63 GB | 10.17 GB | 13.58->12.35! |
| fmgrep, no server | 190.32 s | 12.02 GB | - | 17.8 ms | 43.4 ms | 22.7 ms | 43.9 ms | 22.5 ms | 26.1 ms | 28.2 ms | 43.2 ms | 22.2 ms | 40.9 ms | 640.21 MB | 7.26 GB | 9.67 GB | 12.35->14.58! |
| tgrep | 160.82 s | 9.87 GB | 34.89 s | 157 ms | 248 ms | 460 ms | 740 ms | 560 ms | 679 ms | 505 ms | 661 ms | 293 ms | 446 ms | 28.15 GB | 28.20 GB | 2.54 GB | 14.58->2.82! |
| elgrep | 298.02 s | 12.23 GB | 330.02 s | 40.5 ms | 44.5 ms | 53.4 ms | 65.7 ms | 155 ms | 299 ms | 302 ms | 370 ms | 52.6 ms | 134 ms | 113.72 MB | 1.00 GB | 55.35 GB | 2.82->9.13! |

tgrep printed the same lines as rg on all 54 queries.

elgrep's row ran without watchman's watch of the tree, and so did the tgrep
row before it: the run removed the watch when the tgrep row started, and
tgrep serves with `--no-watch`. The aosp root
holds no `.git` directory, so watchman writes its cookie files
(`.watchman-cookie-*`) into the root, about once a minute; eg-indexd
counts each as a change. With the watch, every build of the tree (about
5 min) raced some, and the row's first query, which waits for a build
that raced none, still waited after 10 min.

After its first build (298.02 s), eg-indexd scanned its 11 probe searches
over 29.33 s: it then drops the watches of the directories its walk
skipped (about 37,000: `.repo` and each project's `.git`), their events
overflow the kernel's inotify queue (16,384 events by default), and it
counts every path as changed until its next build. eg gives "the corpus changed since
the index was published" as its reason, but nothing in the tree
changed: the queue overflowed. The row waited for that before it
timed a query (`ready` 330.02 s); a user would see those scans, about
2.7 s each. No timed query scanned.

elgrep differed from rg on 1 intersection, missing lines in a file that
holds both sides: `MCK_ AND C_Check` (40 lines missed in 1 file). The
file is indexed; eg 1.0.0
anchors the index at the common parent of its search paths under
`--index-dir` (here `external/`) and drops every candidate, while a scan
finds it, so the miss is intermittent.
