# fmgrep for coding agents

How an agent uses fmgrep to search a tree, and the few places where it
behaves differently from rg.

## Mental model

fmgrep is ripgrep over a prebuilt FM-index. Index once, then search from
anywhere below the indexed root:

```sh
fmgrep index .                  # once: writes ./.fmgrep (add it to .gitignore)
fmgrep HscEnv                   # lines as rg prints them; -n adds line numbers
fmgrep -l HscEnv                # files only; -c counts lines per file
fmgrep -i hscenv                # case-insensitive
fmgrep 'Dyn[A-Z]\w+'            # the PATTERN is a regex, as in rg
fmgrep -F 'foo('                # -F: a literal, as in rg
fmgrep -e HscEnv -e DynFlags    # lines with either, one search, as in rg
fmgrep --expr 'HscEnv AND (DynFlags OR /Dyn[A-Z]\w+/)' -l
```

For many searches in a row, keep the index loaded:

```sh
fmgrep serve --listen 127.0.0.1:7777 &     # prints the address once ready; needs watchman
fmgrep --server 127.0.0.1:7777 HscEnv      # the lines a local search prints
fmgrep --server 127.0.0.1:7777 -l HscEnv   # any search flag
fmgrep --server 127.0.0.1:7777 --shutdown
```

## Pitfalls

- The first argument is the PATTERN, a regex as in rg, and the rest are
  PATHs. Pass `-F` for text such as `foo(` or `a.b`. `-e` gives the
  patterns instead, and several make one search of any of them, as in rg.
  `-w`, `-x`, `-v`, `-f` and `-P` are not supported: those flags fail
  with exit 2, as do `--hidden`, `--no-ignore` and `-u`, which no index can
  honour.
- As in rg, a PATH that does not exist is an error: the other PATHs are
  searched, and the exit is 2. A PATH that exists but that the index lacks
  (hidden, ignored, binary, a symlink) is an error too, exit 2: search
  it with rg.
- As in rg, without a PATH only the cwd's subtree is searched, with printed
  paths and `-g` globs relative to the cwd: from `compiler/`,
  `fmgrep -g 'GHC/*.hs' HscEnv` searches `compiler/GHC/*.hs` and prints
  `GHC/...`. From the root, or from outside the tree (`--index`
  elsewhere), the whole tree is searched, relative to its root.
  PATHs resolve from the cwd and print as typed. One file PATH prints no
  file name. Several PATHs print in path order, each file once, under the
  first PATH that keeps it.
- Exit status is rg's: 0 on a match, 1 on no match, 2 on an error.
- `--json` alone prints a counts report. `--json --matches` gives rg's JSON
  event stream.
- `--and`, `--or` and `--expr` are **document-level**: `A AND B` picks files
  holding both, and then prints the lines of either. `AND` and `OR` must be
  capitals. `--and` and `--or` take their patterns with `-e`:
  `fmgrep --and -e A -e B`.
- Put `--` first to search for a pattern named `index`, `serve`, `status` or `trust`.
  `fmgrep status` names the index or server a search here uses; `--json`
  prints the index's manifest, or the server's reply.

## Freshness

An edited or new file is read in full by every search: answers stay
correct, but each costs a read per search, so re-index after many edits.
After `fmgrep index --store-docs` (faster on large trees, about 1.7 times
the disk), searches never read the tree and answer as of index time.
Details: [docs/index-format.md](docs/index-format.md#staleness).

## Troubleshooting

| message | meaning |
|---|---|
| `no .fmgrep index in DIR or any parent` | run `fmgrep index` at the root |
| `unsupported manifest format` | index from another version: remove `.fmgrep`, re-index |
| `manifest.bin is truncated`, or another error naming `manifest.bin` | the index is damaged: remove `.fmgrep`, re-index |
| `error: PATH: No such file or directory (os error 2)` | the PATH does not exist; the other PATHs are searched, and the exit is 2 |
| `error: PATH: not in the index (hidden, ignored, ...); search it with rg` | an index never holds that file or directory: search it with rg |
| `warning: excluding PATH: is missing` | deleted since indexing; skipped |
| `warning: skipping PATH: over 2147483646 bytes` | too large to index; search it with rg |
| `warning: cannot list DIR: Permission denied (...); files under it may be missing from the answer` | a directory new since the index, or one that changed, that this process cannot list: the files new under it are not searched; fix its permissions, or search it with rg |
| `warning: git status: could not open directory 'DIR/': Permission denied; untracked files under it are not searched` | through a shared server, a directory of this checkout that git cannot open: its untracked files are not searched, and its tracked files are answered as the server has them; fix its permissions |
| `warning: skipping PATH: cannot read (...)` | a file new since the index that this process cannot read: it is not searched; fix its permissions, or search it with rg |
| `note: N file(s) changed since indexing` | searches read them in full; re-index |
| `warning: watchman cannot say what changed (...)` | answers are right but each search checks every file; do what the line says |
| `error: cannot use watchman for DIR (...)` | `fmgrep serve` needs watchman; install it, or pass `--no-watch` for a tree that does not change |
| `warning: Using local index DIR, not the server at ADDR (FMGREP_SERVER)` | an index above the cwd answers; the server is not asked |
| `warning: local changes are ignored (...)` | through a shared server, the answer is for the served commit, not for this checkout; the reason says what to change, or pass `--ignore-local-changes` to accept it |
| `warning: asked git what differs from the served commit ...` | a search through a shared server took longer once; later ones ask watchman |
| `warning: FILE is malformed (...); asked the server at ADDR for its status` (or `FILE was written by another fmgrep version`, `cannot read FILE (...)`, `the pin is malformed: not a git commit id`) | FILE, the cache file that keeps the pin of the server's commit, is damaged or of another fmgrep version; the search asked for the status, answered right, and wrote a new file |

Contributing: see [CONTRIBUTING.md](CONTRIBUTING.md); design notes live in `docs/`.
