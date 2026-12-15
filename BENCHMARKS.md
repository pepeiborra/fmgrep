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

The no-server latencies are single timings that come in steps of about
1 ms, so a p50 cell of that row can move one step between runs with no
change in the code.
Files only some rows searched (hidden, symlinked, gitignored, binary) are
listed under the run's results, not failures.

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
  the number to compare with theirs: on aosp 31.84 s, against 1.46 s for
  fmgrep and 34.61 s for tgrep. Then one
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
`v0.3.0`, with the command line of
rg: one PATTERN, a regex by default, `-F` for a literal, `-e` for several),
ripgrep 15.2.0, tgrep 1.0.8, elgrep 1.0.0, watchman v2026.11.09.00 (the
prebuilt release). Every row of
the three tables comes from one run of `scripts/bench.sh` per tree, all on
one instance, measured 2026-12-15 (UTC), searching the checkout in place.
The page cache was dropped before each tree and the tree read once.
[scripts/ec2-bench.sh](scripts/ec2-bench.sh) runs the benchmark on such
an instance.

### Results

### linux

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 114 ms | 114 ms | 114 ms | 117 ms | 121 ms | 227 ms | 132 ms | 183 ms | 114 ms | 126 ms | 10.16 MB | 15.68 MB | - | 1.96->4.26! |
| fmgrep | 20.48 s | 1.11 GB | 102 ms | 4.15 ms | 5.15 ms | 8.79 ms | 14.4 ms | 6.98 ms | 10.8 ms | 16.5 ms | 19.4 ms | 4.93 ms | 7.46 ms | 195.54 MB | 1.29 GB | 5.45 GB | 4.26->6.98! |
| fmgrep `--store-docs` | 27.00 s | 2.64 GB | 5.66 ms | 3.81 ms | 4.47 ms | 6.66 ms | 10.5 ms | 6.02 ms | 9.42 ms | 12.2 ms | 13.4 ms | 4.41 ms | 6.04 ms | 241.53 MB | 1.33 GB | 6.29 GB | 6.98->8.78! |
| fmgrep, no server | 21.57 s | 1.11 GB | - | 8.74 ms | 10.1 ms | 14.1 ms | 21.2 ms | 11.9 ms | 15.8 ms | 25.8 ms | 26.7 ms | 9.76 ms | 12.8 ms | 186.10 MB | 1.01 GB | 6.15 GB | 8.78->10.52! |
| tgrep | 14.37 s | 1.02 GB | 1.80 s | 20.2 ms | 27.4 ms | 41.0 ms | 58.9 ms | 108 ms | 586 ms | 144 ms | 496 ms | 25.4 ms | 98.7 ms | 2.21 GB | 2.27 GB | 303.13 MB | 10.52->8.77! |
| elgrep | 27.65 s | 1.40 GB | 28.07 s | 9.79 ms | 10.8 ms | 23.7 ms | 22.8 ms | 39.7 ms | 1.22 s | 53.6 ms | 921 ms | 10.9 ms | 152 ms | 10.45 MB | 393.98 MB | 6.93 GB | 8.77->8.27! |

tgrep printed the same lines as rg on all 121 queries.

elgrep answered 7 of the 121 queries by scanning: its index refuses a
pattern that selects over 30% of the files.

elgrep differed from rg on 1 intersection, missing lines in a file that
holds both sides: `MARGINING AND PERFCOUNTER` (197 lines missed in 1 file).
Which intersections it misses, and how much, changes from run to run.

### chromium

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 492 ms | 505 ms | 495 ms | 511 ms | 488 ms | 510 ms | 511 ms | 523 ms | 495 ms | 510 ms | 74.71 MB | 80.13 MB | - | 6.06->7.73! |
| fmgrep | 40.72 s | 2.22 GB | 105 ms | 26.1 ms | 51.8 ms | 31.0 ms | 66.3 ms | 4.29 ms | 4.77 ms | 9.89 ms | 15.2 ms | 12.4 ms | 41.6 ms | 223.79 MB | 2.45 GB | 8.09 GB | 7.73->9.80! |
| fmgrep `--store-docs` | 36.93 s | 5.06 GB | 15.7 ms | 17.0 ms | 33.8 ms | 19.2 ms | 42.1 ms | 4.09 ms | 4.39 ms | 9.00 ms | 11.3 ms | 10.1 ms | 27.4 ms | 238.27 MB | 2.45 GB | 9.00 GB | 9.80->12.82! |
| fmgrep, no server | 43.77 s | 2.22 GB | - | 32.2 ms | 61.0 ms | 38.0 ms | 73.8 ms | 8.74 ms | 9.41 ms | 14.3 ms | 20.6 ms | 17.6 ms | 49.3 ms | 145.06 MB | 2.19 GB | 9.15 GB | 12.82->12.14! |
| tgrep | 38.86 s | 2.77 GB | 11.67 s | 184 ms | 429 ms | 497 ms | 856 ms | 155 ms | 392 ms | 139 ms | 578 ms | 197 ms | 509 ms | 6.54 GB | 6.56 GB | 1.05 GB | 12.14->3.61! |
| elgrep | 59.94 s | 3.23 GB | 60.37 s | 48.3 ms | 89.0 ms | 50.6 ms | 132 ms | 186 ms | 1.36 s | 77.0 ms | 882 ms | 60.2 ms | 402 ms | 67.50 MB | 626.94 MB | 16.09 GB | 3.61->6.05! |

tgrep printed the same lines as rg on all 54 queries.

elgrep answered 1 of the 54 queries by scanning: its index refuses a
pattern that selects over 30% of the files. It differed from rg on 8
intersections, missing 2 to 384 lines each: `std::unique_ptr AND
blink::LocalFrame` (384 lines in 40 files), `TODO AND blink::LocalFrame`
(257 in 37), `DCHECK AND net::URLRequest` (251 in 15), `std::vector AND
net::URLRequest` (112 in 21), `-i std::vector AND net::URLRequest` (112
in 21), `-i DCHECK AND net::URLRequest` (67 in 10),
`CurrencyExtendedData AND UnitsDisplayNames` (2 in 1) and `-i
CurrencyExtendedData AND UnitsDisplayNames` (2 in 1).

elgrep's index build, 59.94 s, ran without watchman's watch of the tree.
With the watch, a cookie file that watchman wrote into `.git` during the
build made eg-indexd build a second time before it answered, about 9 s
more.

### aosp

| row | index build | index size | ready | literal p50 | literal mean | regex p50 | regex mean | intersection p50 | intersection mean | -i p50 | -i mean | all p50 | all mean | query footprint | query RSS | index peak RSS | load1 |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| rg | - | - | - | 1.54 s | 1.54 s | 1.55 s | 1.57 s | 1.48 s | 1.48 s | 1.61 s | 1.62 s | 1.54 s | 1.55 s | 319.34 MB | 324.86 MB | - | 4.78->9.79! |
| fmgrep | 191.61 s | 12.02 GB | 1.46 s | 9.61 ms | 31.3 ms | 12.9 ms | 33.6 ms | 13.9 ms | 14.0 ms | 13.3 ms | 32.6 ms | 11.6 ms | 29.3 ms | 695.18 MB | 10.59 GB | 10.95 GB | 9.79->12.91! |
| fmgrep `--store-docs` | 197.25 s | 29.41 GB | 36.5 ms | 8.54 ms | 27.6 ms | 9.46 ms | 30.8 ms | 13.6 ms | 13.1 ms | 12.2 ms | 26.0 ms | 9.46 ms | 25.7 ms | 704.86 MB | 10.60 GB | 10.26 GB | 12.91->12.90! |
| fmgrep, no server | 195.51 s | 12.02 GB | - | 18.4 ms | 42.3 ms | 22.7 ms | 44.2 ms | 27.9 ms | 26.8 ms | 28.5 ms | 43.6 ms | 19.5 ms | 40.5 ms | 641.97 MB | 7.26 GB | 10.54 GB | 12.90->13.58! |
| tgrep | 160.63 s | 9.86 GB | 34.61 s | 154 ms | 244 ms | 476 ms | 731 ms | 555 ms | 675 ms | 507 ms | 674 ms | 291 ms | 444 ms | 28.14 GB | 28.19 GB | 2.62 GB | 13.58->2.05! |
| elgrep | 301.30 s | 12.23 GB | 333.14 s | 38.7 ms | 44.7 ms | 52.6 ms | 64.2 ms | 156 ms | 303 ms | 318 ms | 371 ms | 52.6 ms | 134 ms | 113.72 MB | 992.04 MB | 56.16 GB | 2.05->10.09! |

tgrep printed the same lines as rg on all 54 queries.

elgrep's row ran without watchman's watch of the tree, and so did the tgrep
row before it: the run removed the watch when the tgrep row started, and
tgrep serves with `--no-watch`. The aosp root
holds no `.git` directory, so watchman writes its cookie files
(`.watchman-cookie-*`) into the root, about once a minute; eg-indexd
counts each as a change. With the watch, every build of the tree (about
5 min) raced some, and the row's first query, which waits for a build
that raced none, still waited after 10 min.

After its first build (301.30 s), eg-indexd scanned its 11 probe searches
over 29.17 s: it then drops the watches of the directories its walk
skipped (about 37,000: `.repo` and each project's `.git`), their events
overflow the kernel's inotify queue (16,384 events by default), and it
counts every path as changed until its next build. eg gives "the corpus changed since
the index was published" as its reason, but nothing in the tree
changed: the queue overflowed. The row waited for that before it
timed a query (`ready` 333.14 s); a user would see those scans, about
2.7 s each. No timed query scanned.

elgrep differed from rg on 3 intersections, missing lines in files that
hold both sides: `ndk::ScopedAStatus AND android::base::unique_fd` (6
lines missed in 3 files), `-i ndk::ScopedAStatus AND
android::base::unique_fd` (6 in 3) and `MCK_ AND C_Check` (40 in 1). The
`MCK_ AND C_Check` file is indexed; eg 1.0.0
anchors the index at the common parent of its search paths under
`--index-dir` (here `external/`) and drops every candidate, while a scan
finds it, so the miss is intermittent.
