# fmgrep

fmgrep is grep over a persistent index with efficient support for AND/OR expressions.

Both `grep` and `rg` scan every file of the file tree on every search. With the files in the page cache, that takes `rg` a
median 494 ms on the Chromium repo: not too bad for one search, but a lot for a coding agent that
runs hundreds. `fmgrep` indexes the tree once, allowing it to resolve queries much faster, while following the same format and conventions as `rg`.

An `fmgrep` server answers a query in the Chromium repo in a median 12.7 ms, 39X faster than `rg`,
16X faster than [tgrep](https://github.com/microsoft/tgrep), and 4.4X faster than
[elgrep](https://github.com/eliosai/sngram). With no server, the median query takes 18.5 ms. The index
takes 39 s to build and is 0.78X the size of the repo (medians over all queries; method and every
row in [BENCHMARKS.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/BENCHMARKS.md)).

## Status

fmgrep is experimental software:  
* the index format, the serve protocol and the `--json` output can change in any release.
* the `.fmgrep` directory holds the indexed text unencrypted: treat it as a copy of the source.  
* `fmgrep serve` has no authentication and listens on 127.0.0.1 by default ([SECURITY.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/SECURITY.md)). 
* Linux is the measured platform; macOS works, Windows is unsupported. 

fmgrep is provided as is, under the MIT license, without warranty.

## Install

```sh
cargo install fmgrep
```

or, from a checkout, `cargo install --path crates/fmgrep`. It needs Rust
1.98 or later.

## Dependencies

* [Watchman](https://facebook.github.io/watchman/) is used to keep track of
  tree changes since the index was minted. Without `watchman`, `fmgrep` needs
  to stat every file in the tree unless the index was built with `--store-docs`,
  or the server is started with `fmgrep serve --no-watch`.
  See [docs/watchman.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/watchman.md).
* `git` is used to enable local change tracking in a remote server scenario.
  Without a git repo, local changes are ignored. See [docs/shared-server.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/shared-server.md).

## Usage

Index a tree once, then search from anywhere below it, and
the nearest `.fmgrep` index is used. Add the index `.fmgrep` to `.gitignore`
(a `.fmgrep` file that names a server is committed instead, see below).

```console
$ fmgrep index .
skipped 70 non-text file(s) (binary or NUL); set FMGREP_VERBOSE=1 or pass --verbose to list them
indexed 26787 files (88781005 bytes) -> ./.fmgrep in 1997 ms
$ fmgrep initHscEnv
compiler/GHC.hs
615:    initHscEnv mb_top_dir

compiler/GHC/Driver/Main.hs
46:    , initHscEnv

compiler/GHC/Driver/Main/Hsc.hs
17:    , initHscEnv
142:initHscEnv :: Maybe FilePath -> IO HscEnv
143:initHscEnv mb_top_dir = do
```

`fmgrep` behaves like `rg`, with a subset of `rg` flags, the same output and exit status. These are the main differences:

* **It needs an index, and searches only what the index holds.** It
  never finds a hidden, ignored or binary file, nor a symlink met inside
  a directory, not even with a `-g` glob. A PATH that names a hidden, ignored
  or binary file is an error, as is a PATH outside the indexed tree; `rg`
  searches them. A PATH that is a symlink into the tree is searched as its
  target. A search also finds
  matches in a file edited or added since the index. A file with a NUL byte
  is binary. When the NUL lies past the first 64 KiB, `rg` still prints, and
  `-l` lists, the matches it read before it; `fmgrep` none.
* **It does not search stdin or read a `RIPGREP_CONFIG_PATH` file.** `-` is a
  PATH like any other, not stdin. To filter a pipe, use `rg`.
* **`--json` prints a counts report.** `--json --matches` prints the
  events of `rg`.
* **`index`, `serve`, `status` and `trust` are commands** when they are the first
  word. Put `--` first to search for one of them.

See [docs/usage.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/usage.md) for more details.

To search many times in a row, keep the index loaded in a server.

```console
$ fmgrep serve --listen 127.0.0.1:7777 &
127.0.0.1:7777
$ fmgrep --server 127.0.0.1:7777 -l initHscEnv
compiler/GHC.hs
compiler/GHC/Driver/Main.hs
compiler/GHC/Driver/Main/Hsc.hs
$ fmgrep --server 127.0.0.1:7777 --shutdown
```

With `FMGREP_SERVER=127.0.0.1:7777` set, every search that finds no
`.fmgrep` index goes to that server. A `.fmgrep` file that holds `HOST:PORT`
does the same for the searches below it, once you have run
`fmgrep trust HOST` (loopback needs no trust). To share one server of a git
checkout with a team, index it with `fmgrep index --store-docs`. See
[docs/shared-server.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/shared-server.md).

## Expressions

```sh
fmgrep --and -e HscEnv -e DynFlags       # files holding every PATTERN
fmgrep --or -e HscEnv -e 'Dyn[A-Z]\w+'   # files holding any PATTERN
fmgrep --expr 'HscEnv AND (DynFlags OR /Dyn[A-Z]\w+/)'
```

`--and` and `--or` read each PATTERN as a regex, as a search does. In `--expr`
a word is a literal, and `/re/` is a regex. `AND` and `OR` are capitals,
`AND` binds tighter, and quoting is as in sh. They pick files; fmgrep then
prints the lines of every PATTERN in those files.

## Indexing

```sh
fmgrep index [--store-docs] . # Produces an index of the current folder
```

`index` takes the files `rg --files` lists (`.gitignore`, `.ignore` and
`.rgignore` apply; hidden files and symlinks are skipped), minus binary
files.

A search scans every file it prints. By default it opens them in the tree, 
so answers stay current: edited and new files are scanned in full. With 
`--store-docs` the full text is included in the index, and the tree is no
longer scanned; this reduces latency and enables remote servers without a checkout.

| fmgrep / rg | linux | chromium | aosp |
|---|--:|--:|--:|
| index size | 1.11 GB / - | 2.22 GB / - | 12.02 GB / - |
| files scanned per literal (mean) | 798 / all 95926 | 14219 / all 460962 | 1239 / all 1255240 |
| literal p50 | 4.15 / 113 ms | 25.8 / 487 ms | 10.0 / 1540 ms |
| regex p50 | 8.67 / 115 ms | 31.0 / 491 ms | 13.8 / 1570 ms |

aosp is Android's platform source: 17.4 GB of text in 1.26 M files from
about a thousand repositories. Method and full tables in [BENCHMARKS.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/BENCHMARKS.md).

## How it works

Most indexed search engines build an inverted index of posting lists keyed
by n-grams; fmgrep builds an
[FM-index](https://en.wikipedia.org/wiki/FM-index) instead. This idea was
originally coined and pursued by Nathan Hawkes (@nhawkes) at Meta. 
fmgrep keeps the Burrows-Wheeler transform of the tree, with the id of the 
file at sampled rows ([crates/docfm](https://github.com/pepeiborra/fmgrep/blob/HEAD/crates/docfm/README.md)). The
index is mapped from disk and used in place, so a search touches only
the pages it needs.

An FM-index provides two main operations:

* `count` says how many times a pattern occurs in the tree. It takes
  O(pattern) time, whatever the size of the tree.
* `locate` says which files hold the pattern. It takes O(occurrences) time,
  that is, the number of occurrences of the pattern in the tree. 

fmgrep answers a literal with `locate`, which also gives its count in
each file. An AND `count`s each side and `locate`s the rarest, 
It then either `locate`s or scans each other side, whichever costs less. 
When a PATH or a glob narrows a literal search, fmgrep scans those files if
that costs less than locating.

To answer a regex from the index, fmgrep takes the longest literal that every
match holds, or walks the regex over the index as an automaton. Either
gives candidate files, which are then scanned: in the worst case, a regex
that gives the index nothing to narrow makes every file a candidate.

By comparison, an n-gram index must break a pattern into n-grams. The candidates it finds hold the n-grams, not necessarily the pattern. 
So it must scan the intersection of all the candidates to
confirm. An FM-index looks up a literal whole, so every file it finds
holds the literal. That has three consequences:

* A literal search scans only the files it prints lines from, and `-l`
  scans none. The exception is a file edited since the index, which is
  scanned in full.
* There are no posting lists to intersect, except for the sides of an AND.
* The index is never lowercased to support `-i`: an `-i` query walks all the case variants through the index.
  The case variants are those of Unicode simple case folding.

## Links

- [AGENTS.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/AGENTS.md): using fmgrep from a coding agent
- [docs/usage.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/usage.md): how a search differs from rg, and what
  `status` and `serve` do
- [docs/watchman.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/watchman.md): what fmgrep asks of watchman, and
  what a search costs without it
- [docs/shared-server.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/shared-server.md): a shared server, searched
  from each developer's checkout
- [docs/protocol.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/docs/protocol.md): the serve protocol and `--json`
  report (unstable)
- [BENCHMARKS.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/BENCHMARKS.md): method and full results
- [CHANGELOG.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/CHANGELOG.md): what changed in each release
- [CONTRIBUTING.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/CONTRIBUTING.md) and [SECURITY.md](https://github.com/pepeiborra/fmgrep/blob/HEAD/SECURITY.md)

## License

MIT; see [LICENSE](https://github.com/pepeiborra/fmgrep/blob/HEAD/LICENSE).
