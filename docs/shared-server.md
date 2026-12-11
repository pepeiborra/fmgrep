# Searching a shared server from a checkout

How a team shares one `fmgrep serve` of a large git tree, and how a
search from a developer's own checkout accounts for the changes that
checkout holds.

## Set up the server

One machine indexes a clean checkout of one commit with `--store-docs`
and serves the index. `--store-docs` stores the files in the index. When
they are exactly the files of the checked-out commit, the index also
records that commit, the served commit
([conditions](index-format.md#served-commit)). Pass
`--require-served-commit` to make the build fail when it cannot record
one.

```console
server$ git -C /srv/repo checkout -q origin/main
server$ fmgrep index --store-docs /srv/repo
note: the index holds commit 81b12d888b2bce896b8745567cfb620cfaf73e1b
server$ fmgrep status /srv/repo | grep commit
commit: git 81b12d888b2bce896b8745567cfb620cfaf73e1b
server$ fmgrep serve /srv/repo --listen 0.0.0.0:7777 &
```

A `--store-docs` index keeps a copy of every file. Serving it never
reads the tree, so it needs no watchman. It answers as of the time of
indexing. It is 1.7 to 1.8 times the size of the text
([BENCHMARKS.md](../BENCHMARKS.md)).

To learn the commit, `fmgrep index --store-docs` runs `git` at the top
of a git checkout. If git is missing, or the files are not exactly the
commit's, the index records no commit and prints a note that says why.
The manifest keeps the reason, and `fmgrep status` prints it as
`why_no_commit`.

Pass `--require-served-commit` to make a missing commit an error. The
build then exits 2 with the reason and leaves no index. Git alone can
tell some reasons, such as an edited file. Then the build fails before
it reads a file. Use it when every client must be able to search its own
changes.

## Set up the clients

A client finds the server in this order, first match wins:

1. `--server HOST:PORT`.
2. The nearest `.fmgrep` at or above the cwd. A directory is a local index. A
   file is a witness file: it holds one `HOST:PORT` (blank lines and lines
   starting with `#` are skipped), and the search goes to that server if the
   host is [trusted](#trusting-remote-servers).
3. `FMGREP_SERVER=HOST:PORT`.

Commit a witness file so nobody has to set the variable:

```console
client$ cat ~/src/repo/.fmgrep
server:7777
client$ cd ~/src/repo/compiler && fmgrep -l initHscEnv
```

With `--server`, a witness file, or `FMGREP_SERVER`, a client outside a git
checkout searches the whole index; inside one it must hold the served commit
(`git fetch` brings it).

With a witness file or `FMGREP_SERVER`, a server that does not accept a
connection within 3 s, for each of its addresses, is an error (exit 2) that
names the server and the file or variable; a witness file never falls back to a
search of the working tree. `--server` falls back to a local index above the
cwd, as before.

To index a directory that holds a witness file, pass `--output PATH`: `fmgrep
index DIR` refuses it otherwise. If `.gitignore` hides `.fmgrep`, add the file
with `git add -f .fmgrep`.

## Trusting remote servers

A witness file chooses the server, so a clone you do not control could send
your patterns and the paths of your changed files to a host of its choice.
Run `fmgrep trust server:7777` once per host. Without it, the search and
`fmgrep status` fail with exit 2. They do not fall back to `FMGREP_SERVER` or
to an index further up:

```text
error: /home/dev/src/repo/.fmgrep names the server at server:7777, and server is not a trusted host; to trust it, run: fmgrep trust server:7777
```

The trusted hosts are in `~/.config/fmgrep/trusted-hosts` (or under
`$XDG_CONFIG_HOME`), one `HOST` or `HOST:PORT` per line; `fmgrep trust HOST`
trusts every port. Loopback is always trusted. `--server` and
`FMGREP_SERVER` need no trust: you typed them.

## Client search output

The output is what a local index of the checkout would print. To print
it, the client asks git where the checkout differs from the served
commit (edits, new and deleted files, commits on top, another branch).
It searches those files itself and asks the server to leave them out.
Without git on the client, it prints the server's answer, which lacks
the client's own changes, with a warning that they are ignored.
The first search asks git; later ones ask
[watchman](watchman.md) what changed since, and without it
every search asks git. Later searches also skip the server's status
request: the client remembers the served commit in a pin
([details](index-format.md#watchman)) and asks again only when the
server has moved.

## When local changes are ignored

When git cannot list the differences soundly, the client prints the
server's answer alone, with one warning that says why:

```console
warning: local changes are ignored (git converts files (core.autocrlf=true)); these results are the server's alone; use --ignore-local-changes to avoid this warning
```

The causes include:

- the cwd is in no git checkout, or the checkout lacks the served
  commit;
- git hides or converts files: assume-unchanged or skip-worktree
  entries, a sparse checkout, a filter, line-ending, `ident` or encoding
  conversion that applies to a tracked file (not `eol=crlf` from the
  repository's own `.gitattributes`, nor `text` where it changes nothing);
- the checkout holds a submodule, or an `.ignore` or `.rgignore` file
  above it holds a pattern that can match a file of it (a `.gitignore`
  above a repository applies to nothing in it, as in rg, nor does a
  pattern such as `/clone/` that names the checkout or a path outside it);
- more than 10,000 files differ or would be searched;
- the server reports no served commit (a `--store-docs` index that
  recorded none, or a files-layout server searched from outside its
  tree), or one that is not a full git commit id. The warning then says
  why: the reason that the index build gave (`the server at ADDR reports
  no served commit: the checkout holds a submodule (agents/internal)`),
  or that only a `--store-docs` index records one.

[protocol.md](protocol.md#from-a-checkout) has the full list. Every
search checks again, and warns again.

`--ignore-local-changes` asks for the server's answer alone: the client
runs no git or watchman and prints no warning.

## Limits

- git only; Sapling is not supported.
- Under `eol=lf`, `text`, `text=auto` or `core.autocrlf=input`, a tracked
  file whose copy holds CRLF where its blob holds LF is clean for git status:
  one saved with CRLF and then staged or committed, or one that a checkout
  under an earlier `core.autocrlf=true` or `core.eol=crlf` wrote. The client
  prints the server's copy of it: a pattern with `\r`, `$`, `.` or `\s` can
  differ from rg's answer, with no warning. Watchman reports such a file
  only if it changes after the search that asked git.
- fmgrep runs git without `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT`
  (what `git -c` passes to child processes), so a line-ending setting given
  that way is not seen: a local `core.autocrlf=input` under an exported
  `core.autocrlf=true` can print the server's copy of a file that git
  counts as changed.
- A server that lags behind the clone's commit, where the later commit dropped
  a conversion that the served commit made (a `.gitattributes` with
  `*.txt ident` deleted), gives the server's answer and the warning that git
  converts files, even for a fresh clone whose files hold the blobs' bytes:
  the attributes cannot tell that clone from a checkout that moved from the
  served commit and kept `$Id: ...$`. Index the server's checkout again at the later commit.
- Only a `--store-docs` index records a served commit, so the server
  holds a copy of the files.
- An ignore file that differs from the commit makes the client search
  its whole directory. At the top of a large tree, that passes the
  10,000-file limit, and the search falls back to the server's answer
  alone.
- Files that git ignores but rg searches (a `!` rule in `.ignore`, or
  an anchored rule such as `/out/` in the global excludes file, when
  searching from a subdirectory or from above the checkout) are not seen.
- From a checkout of the served commit, the client applies its own global
  excludes file to the server's answer; from anywhere else the answer follows
  the server's, and a search says so when the client's file is not empty,
  unless it is run with `--ignore-local-changes`. Put build output in the
  project's `.gitignore` ([usage](usage.md#the-global-excludes-file)).
- When the server moves to a new commit during a search, the search
  stops and asks to be run again.
- The client and the server must be the same fmgrep version.
- The server answers 16 connections at once and closes one that is idle for
  5 minutes. A 17th client waits until a connection closes, up to the listen
  backlog (about 128 clients); past it a client fails after 3 s.
- The server has no authentication, and its index holds the source:
  serve on a network you trust ([SECURITY.md](../SECURITY.md)).

Other limits, such as renames on a file system that ignores case:
[protocol.md](protocol.md#from-a-checkout).
