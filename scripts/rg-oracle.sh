#!/usr/bin/env bash
#
# scripts/rg-oracle.sh: byte-for-byte diff of fmgrep's output against rg.
#
# Stages a fixture tree, indexes it into its .fmgrep, then compares our stdout
# (from the root; PATH and no-PATH cases from sub/, finding the index by
# walking up) and exit status with rg's for every output flag combination.
# Both tools are given the same words wherever rg takes them: the pattern
# after `--` and then the PATHs, or -e patterns, or a PATH that does not
# exist. A PATH that exists and that the index lacks (hidden, binary, a
# symlink, ignored) is an error only ours gives: its lines are rg's over the
# other PATHs, and its exit is 2. A directory in which rg reads nothing (empty,
# or holding only hidden or binary files) is no error: rg exits 1 there too.
# Sibling names are chosen so rg's per-directory DFS (`--sort path`) and our
# sorted relative paths agree (`a.txt` vs `a/b.txt` would not).
#
# The tree is a git repository with ignore files, so rg's default rules and
# ours must agree. Without --store-docs every case runs twice: on the indexed
# tree, backdated so discovery prunes by directory stamp, then on a stale one
# (files edited, deleted, renamed and added after index, .gitignore edited in
# place), where each search must print exactly four warnings: the deleted
# file, the one moved with its directory, the one turned binary, and the
# changed ignore file.
#
# --serve repeats every case through `--server` (lines `srv`): same stdout and
# exit status, and no stderr. With --store-docs the index records no commit,
# so the client warns that local changes are ignored: that one warning is
# allowed. The server asks a private watchman daemon (its
# own socket, state and log under a temporary directory; never the user's
# daemon), from $FMGREP_TEST_WATCHMAN or else `watchman` on PATH, before
# each query, so it serves the stale pass without a restart. Without
# watchman (FMGREP_TEST_WATCHMAN set empty, or none on PATH) it serves with
# --no-watch and is started again after the stale edits, with a note.
#
# --corpus DIR indexes DIR instead and checks AND / OR pairs of GHC terms:
# -l, -c and --count-matches against rg over the manifest's files, the
# served counts, --and / --or and --expr of the served label; then -g sets:
# our -l of every line and of a literal, local and served, against rg's walk
# with the same globs over the manifest's files; then, for the files layout,
# PATH and no-PATH sets the same way from DIR/compiler. Needs jq.
#
# --remote makes the tree a real git repository, indexes it with
# --store-docs (which must record its commit as the served commit), serves
# it, clones it into another repository (as a kept clone is: that
# .gitignore ignores most of the fixture and the clone itself, and its
# .ignore brings the clone back by its path), and runs every case from the
# clone through the server
# (FMGREP_SERVER) against rg in the clone; the stale pass edits the clone.
# The client asks git, or the private watchman daemon as --serve finds one,
# and its lines that say so are not counted as warnings. git config, HOME
# and the global excludes are the work directory's, never the user's (with
# --serve too: a server search warns about a global excludes file).
#
# Needs rg and builds release, so it is not part of scripts/check.sh. Ends with
# `pass N / fail M` (plus the served count); exits 1 if any case
# differs, 2 on a usage error or an index whose manifest contradicts the flag.
#
# Usage: scripts/rg-oracle.sh [--store-docs] [--serve | --remote]
#        scripts/rg-oracle.sh --corpus DIR [--store-docs]

set -euo pipefail
# Flags hold globs, word-split unquoted.
set -f

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

command -v rg >/dev/null || { echo "rg is not on PATH"; exit 2; }

STORE_DOCS=false
INDEX_FLAGS=()
SERVE=false
REMOTE=false
CORPUS_DIR=""
usage() {
    sed -n '/^# Usage:/,/^$/s/^# \{0,1\}//p' "${BASH_SOURCE[0]}" >&2
    exit 2
}
while [[ $# -gt 0 ]]; do
    case "$1" in
    --store-docs) STORE_DOCS=true; INDEX_FLAGS=(--store-docs) ;;
    --serve) SERVE=true ;;
    --remote) REMOTE=true ;;
    --corpus) [[ $# -ge 2 ]] || usage; CORPUS_DIR="$2"; shift ;;
    *) usage ;;
    esac
    shift
done
if [[ -n "$CORPUS_DIR" && ("$SERVE" == true || "$REMOTE" == true) ]]; then usage; fi
if [[ "$SERVE" == true && "$REMOTE" == true ]]; then usage; fi
if [[ "$REMOTE" == true ]]; then
    STORE_DOCS=true
    INDEX_FLAGS=(--store-docs)
fi
if [[ -n "$CORPUS_DIR" ]]; then
    command -v jq >/dev/null || { echo "jq is not on PATH"; exit 2; }
    CORPUS="$(cd "$CORPUS_DIR" && pwd)" || exit 2
fi

cargo build --release --locked -p fmgrep >&2
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/fmgrep"

WORK="$(mktemp -d)"
SERVER=""
ADDR=""
stop_server() {
    if [[ -n "$SERVER" ]]; then
        "$BIN" --server "$ADDR" --shutdown > /dev/null 2>&1 || kill "$SERVER" 2> /dev/null || true
        wait "$SERVER" 2> /dev/null || true
    fi
    SERVER=""
    ADDR=""
}
DAEMON=""
stop_daemon() {
    if [[ -n "$DAEMON" ]]; then
        kill "$DAEMON" 2> /dev/null || true
        wait "$DAEMON" 2> /dev/null || true
    fi
}
trap 'stop_server; stop_daemon; rm -rf "$WORK"' EXIT
# Records of the server's tokens stay in the work directory.
export XDG_CACHE_HOME="$WORK/cache"
if [[ "$REMOTE" == true || "$SERVE" == true ]]; then
    # git and rg read only the work directory's config and excludes, and a
    # search through a server does not warn about the user's global excludes.
    mkdir -p "$WORK/home"
    : > "$WORK/gitconfig"
    export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config"
    export GIT_CONFIG_GLOBAL="$WORK/gitconfig" GIT_CONFIG_SYSTEM="$WORK/gitconfig"
    export GIT_AUTHOR_NAME=oracle GIT_AUTHOR_EMAIL=oracle@example.com
    export GIT_COMMITTER_NAME=oracle GIT_COMMITTER_EMAIL=oracle@example.com
    unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
fi
# Flags of every server: none when it asks the private daemon.
SERVE_FLAGS=(--no-watch)
if [[ "$SERVE" == true || "$REMOTE" == true ]]; then
    WATCHMAN="${FMGREP_TEST_WATCHMAN-$(command -v watchman || true)}"
    if [[ -n "$WATCHMAN" ]]; then
        # min_acceptable_nice_value: watchman refuses to start at a raised
        # nice value; root_files []: watch the tree itself.
        mkdir -p "$WORK/w"
        echo '{"min_acceptable_nice_value": 19, "root_files": []}' > "$WORK/w/config.json"
        WATCHMAN_CONFIG_FILE="$WORK/w/config.json" "$WATCHMAN" --foreground \
            --sockname="$WORK/w/sock" --statefile="$WORK/w/state" --logfile="$WORK/w/log" \
            --pidfile="$WORK/w/pid" < /dev/null >> "$WORK/w/out" 2>&1 &
        DAEMON=$!
        for _ in $(seq 200); do
            [[ -S "$WORK/w/sock" ]] && break
            sleep 0.05
        done
        [[ -S "$WORK/w/sock" ]] || { echo "watchman did not start"; cat "$WORK/w/out"; exit 2; }
        export WATCHMAN_SOCK="$WORK/w/sock"
        SERVE_FLAGS=()
    elif [[ "$REMOTE" == true ]]; then
        # No daemon: the client asks git each time, and starts none.
        export WATCHMAN_SOCK="$WORK/no-daemon"
    fi
fi
# `serve $1` in the background (`$2` in errors): pid into `$3`, address into `$4`.
spawn_serve() {
    local ready="$WORK/ready.$3"
    : > "$ready"
    "$BIN" serve "$1" ${SERVE_FLAGS[@]+"${SERVE_FLAGS[@]}"} > "$ready" 2>> "$WORK/serve.err" &
    printf -v "$3" %s "$!"
    for _ in $(seq 300); do
        [[ -s "$ready" ]] && break
        sleep 0.1
    done
    printf -v "$4" %s "$(head -n1 "$ready")"
    [[ -n "${!4}" ]] || { echo "$2 did not become ready"; cat "$WORK/serve.err"; exit 2; }
}

RG_COMMON=(-a --sort path)
# --iglob: rg adds them after every -g, so a case's own globs cannot undo them.
RG_SKIP=(--iglob '!k.dat' --iglob '!nul.dat')
TERM=alpha
# A case runs ours from $CORPUS$AT with PATHS, rg from the root over RG_PATHS
# unless RG_HERE runs it beside us with PATHS; WANT overrides WARNINGS.
AT=""
PATHS=""
RG_PATHS=.
RG_HERE=""
WANT=""
FAIL=0
PASS=""
WARNINGS=0
OK=0
FAILED=0
SERVED=0
RC=0

# The warning lines of stderr file $1, but the one that says a search through
# a server asked git (--remote): they depend on watchman, not on the case.
warnings_in() {
    grep '^warning:' "$1" | grep -c -v -e '^warning: watchman cannot say what changed' \
        -e '^warning: asked git what differs' || true
}

# The case just run, again through the `--serve` server: no stderr unless the
# local search refused, and its exit status, RC.
served() {
    [[ -n "$ADDR" ]] || return 0
    local name="$1" rc=0
    shift
    ( cd "$CORPUS$AT" && "$BIN" --server "$ADDR" "$@" ) > "$WORK/srv" 2> "$WORK/srv.err" || rc=$?
    # The tree holds .git, and stored docs that record no commit ignore its
    # edits: the client says so.
    if [[ "$STORE_DOCS" == true ]]; then
        grep -vF "warning: local changes are ignored (the server at $ADDR reports no served commit" \
            "$WORK/srv.err" > "$WORK/srv.rest" || true
        mv "$WORK/srv.rest" "$WORK/srv.err"
    fi
    if [[ "$rc" != "$RC" || ("$RC" != 2 && -s "$WORK/srv.err") ]]; then
        echo "FAIL srv $PASS$name  (exit $rc, want exit $RC and no stderr)"
        cat "$WORK/srv.err"
        FAIL=1
        FAILED=$((FAILED + 1))
    elif cmp -s "$WORK/ours" "$WORK/srv"; then
        echo "srv $PASS$name"
        SERVED=$((SERVED + 1))
    else
        echo "FAIL srv $PASS$name  (differs from the local search)"
        diff -u "$WORK/ours" "$WORK/srv" || true
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
}

# One case: name, our flags, rg's flags (both space-separated), term. Both
# tools get the same words: the term after --, then the PATHs; or, when
# EONLY is set, no term, for the flags hold the patterns (-e).
check() {
    local name="$1" mine="$2" theirs="$3" term="${4-$TERM}" rgrc pat=(-- "${4-$TERM}")
    [[ -z "${EONLY:-}" ]] || pat=()
    RC=0
    # shellcheck disable=SC2086
    ( cd "$CORPUS$AT" && "$BIN" $mine ${pat[@]+"${pat[@]}"} $PATHS ) > "$WORK/ours" 2> "$WORK/err" || RC=$?
    set +e
    if [[ -n "$RG_HERE" ]]; then
        # shellcheck disable=SC2086
        ( cd "$CORPUS$AT" && rg "${RG_COMMON[@]}" $theirs "${RG_SKIP[@]}" ${pat[@]+"${pat[@]}"} $PATHS < /dev/null ) > "$WORK/theirs"
        rgrc=$?
    else
        # rg prints ./ before the paths of RG_PATHS=.; ours are root-relative.
        # shellcheck disable=SC2086
        ( cd "$CORPUS" && rg "${RG_COMMON[@]}" $theirs "${RG_SKIP[@]}" ${pat[@]+"${pat[@]}"} $RG_PATHS < /dev/null ) | sed 's|\./||g' > "$WORK/theirs"
        rgrc="${PIPESTATUS[0]}"
    fi
    set -e
    if [[ "$RC" != "$rgrc" ]]; then
        echo "FAIL $PASS$name  (exit $RC, rg exits $rgrc)"
        cat "$WORK/err"
        FAIL=1
        FAILED=$((FAILED + 1))
    elif [[ "$(warnings_in "$WORK/err")" != "${WANT:-$WARNINGS}" ]]; then
        echo "FAIL $PASS$name  (want ${WANT:-$WARNINGS} warning line(s))"
        cat "$WORK/err"
        FAIL=1
        FAILED=$((FAILED + 1))
    elif diff -u "$WORK/theirs" "$WORK/ours" > "$WORK/diff"; then
        echo "ok   $PASS$name"
        OK=$((OK + 1))
    else
        echo "FAIL $PASS$name  (ours: $mine $PATHS | rg: $theirs $RG_PATHS)"
        cat "$WORK/diff"
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
    # shellcheck disable=SC2086
    served "$name" $mine ${pat[@]+"${pat[@]}"} $PATHS
}

# A case whose flags hold the patterns (-e): the same flags for both tools.
check_e() {
    EONLY=1 check "$@"
}

# A filter case in lines and -l: name, our flags, rg's flags, rg's PATHs
# (default ., none when empty), and `tb` when it searches tb.txt, whose read
# warns in the stale pass.
filtered() {
    RG_PATHS="${4-.}"
    [[ "${5:-}" == tb ]] || WANT=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
    check "$1 [lines]" "--heading -n $2" "--heading -n $3"
    check "$1 [-l]" "$2 -l" "-l $3"
    RG_PATHS=.
    WANT=""
}

# A case that the search refuses, with exit 2, before it reads the file that
# turned binary: one warning fewer than the stale pass says.
refused() {
    WANT=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
    check "$@"
    WANT=""
}

# A PATH that exists and that the index lacks (hidden, binary, a symlink,
# ignored): rg searches it and an index cannot, so ours is an error and exit
# 2, with the lines that rg prints for the other PATHs alone: name, our
# flags, those PATHs (none when empty; directories, so that rg names the
# files as ours does), the PATH the index lacks.
unindexed() {
    local name="$1" mine="$2" good="$3" bad="$4" b ok=1
    RC=0
    # shellcheck disable=SC2086
    ( cd "$CORPUS" && "$BIN" $mine -- "$TERM" $good $bad ) > "$WORK/ours" 2> "$WORK/err" || RC=$?
    : > "$WORK/theirs"
    if [[ -n "$good" ]]; then
        set +e
        # shellcheck disable=SC2086
        ( cd "$CORPUS" && rg "${RG_COMMON[@]}" $mine "${RG_SKIP[@]}" -- "$TERM" $good < /dev/null ) > "$WORK/theirs"
        set -e
    fi
    for b in $bad; do
        grep -q "^error: $b: not in the index" "$WORK/err" || ok=0
    done
    if [[ "$RC" != 2 || "$ok" != 1 ]]; then
        echo "FAIL $PASS$name  (exit $RC, want 2 and an error for each of: $bad)"
        cat "$WORK/err"
        FAIL=1
        FAILED=$((FAILED + 1))
    elif diff -u "$WORK/theirs" "$WORK/ours" > "$WORK/diff"; then
        echo "ok   $PASS$name"
        OK=$((OK + 1))
    else
        echo "FAIL $PASS$name  (ours: $mine $good $bad | rg: $mine $good)"
        cat "$WORK/diff"
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
    # shellcheck disable=SC2086
    served "$name" $mine -- "$TERM" $good $bad
}

# A case from sub/ in lines and -l, rg beside us with the same PATHs: name,
# flags (ours and rg's), PATHs (none when empty), then `tb` as for filtered.
pathed() {
    AT=/sub
    PATHS="$3"
    RG_HERE=1
    [[ "${4:-}" == tb ]] || WANT=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
    check "$1 [lines]" "--heading -n $2" "--heading -n $2"
    check "$1 [-l]" "$2 -l" "-l $2"
    AT=""
    PATHS=""
    RG_HERE=""
    WANT=""
}

# From sub/, rg beside us: name, our flags, rg's flags, our PATHs (default
# one file, which rg prints no file name for).
alone() {
    AT=/sub
    PATHS="${4-../a.txt}"
    RG_HERE=1
    WANT=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
    check "$1" "$2" "$3"
    AT=""
    PATHS=""
    RG_HERE=""
    WANT=""
}

# Expressions (--expr-json, then the same tree as --expr text). Tokens:
# `t:lit` / `r:regex` leaves, `and{` / `or{` ... `}` nodes. A leaf's files are
# `rg -l` of it; nodes intersect or unite them. The truth is rg -e leaf1 -e
# leaf2 ... over those files.
TOK=()
POS=0
JSON=""
TEXT=""
RGE=()
MFLAGS=""
OURS=()

json_str() {
    local v="${1//\\/\\\\}"
    printf '"%s"' "${v//\"/\\\"}"
}

# A /regex/ leaf: unescaped '/' becomes '\/'; '\x' pairs are kept.
re_text() {
    local s="$1" o=""
    while [[ -n "$s" ]]; do
        case "$s" in
        \\?*) o+="${s:0:2}"; s="${s:2}" ;;
        /*) o+='\/'; s="${s:1}" ;;
        *) o+="${s:0:1}"; s="${s:1}" ;;
        esac
    done
    printf '/%s/' "$o"
}

# Parse the node at TOK[POS] into JSON, TEXT and RGE; write its sorted files to $1.
node() {
    local out="$1" tok="${TOK[$POS]}"
    POS=$((POS + 1))
    case "$tok" in
    'and{' | 'or{')
        local op="${tok%\{}" first=1 sub="$1.sub" word
        word="$(tr '[:lower:]' '[:upper:]' <<< "$op")"
        JSON+="{\"$op\":["
        TEXT+="("
        while [[ "${TOK[$POS]}" != "}" ]]; do
            [[ "$first" == 1 ]] || { JSON+=","; TEXT+=" $word "; }
            node "$sub"
            if [[ "$first" == 1 ]]; then
                cp "$sub" "$out"
            elif [[ "$op" == and ]]; then
                LC_ALL=C comm -12 "$out" "$sub" > "$out.tmp" && mv "$out.tmp" "$out"
            else
                LC_ALL=C sort -u "$out" "$sub" > "$out.tmp" && mv "$out.tmp" "$out"
            fi
            first=0
        done
        POS=$((POS + 1))
        JSON+="]}"
        TEXT+=")"
        ;;
    t:* | r:*)
        local val="${tok#?:}" key=regex pat
        pat="$val"
        if [[ "$tok" == t:* ]]; then
            key=term
            pat="$(printf '%s' "$val" | sed 's/[][\.*^$+?(){}|/]/\\&/g')"
        fi
        JSON+="{\"$key\":$(json_str "$val")}"
        if [[ "$key" == term ]]; then TEXT+="$(json_str "$val")"; else TEXT+="$(re_text "$val")"; fi
        RGE+=(-e "$pat")
        if [[ -n "$CORPUS_DIR" ]]; then
            rg_list "$WORK/all0" -l -e "$pat" | LC_ALL=C sort > "$out"
        else
            set +e
            # shellcheck disable=SC2086
            ( cd "$CORPUS" && rg "${RG_COMMON[@]}" "${RG_SKIP[@]}" $MFLAGS -l -e "$pat" . ) | sed 's|^\./||' | LC_ALL=C sort > "$out"
            set -e
        fi
        ;;
    *) echo "bad expression token $tok" >&2; exit 2 ;;
    esac
}

# Parse the tokens into JSON, TEXT and RGE; write their sorted files to $WORK/members.
parse() {
    TOK=("$@")
    POS=0
    JSON=""
    TEXT=""
    RGE=()
    node "$WORK/members"
}

# One expression case: name, our flags, rg's flags, then the tokens. Runs
# --expr-json, then --expr as its own `expr-text-*` check; OURS instead if set.
check_expr() {
    local name="$1" mine="$2" theirs="$3" w form
    shift 3
    MFLAGS=""
    for w in $theirs; do
        case "$w" in -i | -U | -w | -x | --multiline-dotall) MFLAGS+=" $w" ;; esac
    done
    parse "$@"
    : > "$WORK/theirs"
    local rgrc=1
    if [[ -s "$WORK/members" ]]; then
        local files=()
        while IFS= read -r w; do files+=("$w"); done < "$WORK/members"
        set +e
        # shellcheck disable=SC2086
        ( cd "$CORPUS" && rg "${RG_COMMON[@]}" "${RG_SKIP[@]}" -H $theirs "${RGE[@]}" -- "${files[@]}" ) > "$WORK/theirs"
        rgrc=$?
        set -e
    fi
    local forms=(json text) argv
    [[ ${#OURS[@]} -gt 0 ]] && forms=(flags)
    for form in "${forms[@]}"; do
        case "$form" in
        json) argv=(--expr-json "$JSON") ;;
        text) name="${name/expr-/expr-text-}"; argv=(--expr "$TEXT") ;;
        flags) argv=("${OURS[@]}") ;;
        esac
        RC=0
        # shellcheck disable=SC2086
        ( cd "$CORPUS" && "$BIN" $mine "${argv[@]}" ) > "$WORK/ours" 2> "$WORK/err" || RC=$?
        if [[ "$RC" != "$rgrc" ]]; then
            echo "FAIL $PASS$name  (exit $RC, rg exits $rgrc)"
            cat "$WORK/err"
            FAIL=1
            FAILED=$((FAILED + 1))
        elif [[ "$(warnings_in "$WORK/err")" != "$WARNINGS" ]]; then
            echo "FAIL $PASS$name  (want $WARNINGS warning line(s))"
            cat "$WORK/err"
            FAIL=1
            FAILED=$((FAILED + 1))
        elif diff -u "$WORK/theirs" "$WORK/ours" > "$WORK/diff"; then
            echo "ok   $PASS$name"
            OK=$((OK + 1))
        else
            echo "FAIL $PASS$name  (ours: $mine ${argv[*]} | rg: $theirs ${RGE[*]})"
            cat "$WORK/diff"
            FAIL=1
            FAILED=$((FAILED + 1))
        fi
        # shellcheck disable=SC2086
        served "$name" $mine "${argv[@]}"
    done
    OURS=()
}

# OURS: `--$1` and each leaf after -e: a regex leaf as it is, a pattern as
# in rg; a literal leaf as it is under FIXED=-F, else escaped, as the leaf
# of a regex search would be. FIXED=-F needs leaves that are all literals.
terms() {
    local op="$1" tok
    shift 2
    OURS=("--$op" ${FIXED:+"$FIXED"})
    for tok in "$@"; do
        if [[ "$tok" == t:* && -z "${FIXED:-}" ]]; then
            OURS+=(-e "$(printf '%s' "${tok#t:}" | sed 's/[][\.*^$+?(){}|/]/\\&/g')")
        else
            OURS+=(-e "${tok#?:}")
        fi
    done
}

# `--and` / `--or` over the leaves; the truth is check_expr's for the same node.
check_flags() {
    local name="$1" mine="$2" theirs="$3" op="$4"
    shift 4
    terms "$op" "$mine" "$@"
    check_expr "$name" "$mine" "$theirs" "$op{" "$@" '}'
}

flag_cases() {
    local label="$1" m="$2"
    shift 2
    check_flags "flags-lines    [$label]" "--heading -n $m"      "--heading -n"      "$@"
    check_flags "flags-no-head  [$label]" "$m --no-heading -n"   "--no-heading -n"   "$@"
    check_flags "flags-count    [$label]" "$m -c"                "-c"                "$@"
    check_flags "flags-countm   [$label]" "$m --count-matches"   "--count-matches"   "$@"
    check_flags "flags-files    [$label]" "$m -l"                "-l"                "$@"
    check_flags "flags-only     [$label]" "--heading -n $m -o"   "--heading -n -o"   "$@"
    check_flags "flags-context  [$label]" "--heading -n $m -C 1" "--heading -n -C 1" "$@"
}

expr_cases() {
    local label="$1"
    shift
    check_expr "expr-lines     [$label]" "--heading -n"    "--heading -n"      "$@"
    check_expr "expr-no-head   [$label]" "--no-heading -n" "--no-heading -n"   "$@"
    check_expr "expr-count     [$label]" "-c"              "-c"                "$@"
    check_expr "expr-countm    [$label]" "--count-matches" "--count-matches"   "$@"
    check_expr "expr-files     [$label]" "-l"              "-l"                "$@"
    check_expr "expr-only      [$label]" "--heading -n -o" "--heading -n -o"   "$@"
    check_expr "expr-context   [$label]" "--heading -n -C 1" "--heading -n -C 1" "$@"
}

# The manifest of index dir $1 into $WORK/manifest; exits 2 unless it
# records STORE_DOCS.
manifest_ok() {
    "$BIN" status --json "$1" > "$WORK/manifest" || exit 2
    grep -q "\"store_docs\": *$STORE_DOCS[,}]" "$WORK/manifest" ||
        { echo "the index manifest does not record store_docs=$STORE_DOCS" >&2; exit 2; }
}

# rg over the NUL-separated file list $1 from the corpus root; any rg error exits 2.
rg_list() {
    local list="$1"
    shift
    [[ -s "$list" ]] || return 0
    ( cd "$CORPUS" && xargs -0 rg -a -H "$@" -- < "$list" 2> "$WORK/rgerr" ) || true
    [[ ! -s "$WORK/rgerr" ]] || { cat "$WORK/rgerr" >&2; exit 2; }
}

# Our sorted output for "$@" into $1; exit 1 (no match) is no error.
ours() {
    local out="$1"
    shift
    { "$BIN" --index "$IDX" "$@" 2> /dev/null || [[ $? == 1 ]]; } | LC_ALL=C sort > "$out"
}

# One --corpus pair: and|or, then two leaves.
pair() {
    local op="$1" fail="" untimed='del(.index_time_us, .queries[].latency_us)' unnamed='del(.index_time_us, .queries[].latency_us, .queries[].term, .queries[].leaves[]?.term)' name flag docs sum served rc=0 exact total label
    name="$(tr '[:lower:]' '[:upper:]' <<< "$op")"
    MFLAGS=""
    parse "$op{" "$2" "$3" '}'
    # Two literals go with -F; a literal beside a regex, escaped.
    [[ "$2$3" != *r:* ]] && FIXED=-F || FIXED=""
    terms "$op" "" "$2" "$3"
    FIXED=""
    tr '\n' '\0' < "$WORK/members" > "$WORK/members0"
    cp "$WORK/members" "$WORK/theirs-l"
    for flag in -l -c --count-matches; do
        if [[ "$flag" != -l ]]; then
            rg_list "$WORK/members0" "$flag" "${RGE[@]}" | LC_ALL=C sort > "$WORK/theirs$flag"
        fi
        ours "$WORK/ours$flag" "$flag" --expr-json "$JSON"
        ours "$WORK/flags$flag" "$flag" "${OURS[@]}"
        cmp -s "$WORK/theirs$flag" "$WORK/ours$flag" || fail+=" $flag"
        cmp -s "$WORK/ours$flag" "$WORK/flags$flag" || fail+=" flags$flag"
    done
    docs="$(wc -l < "$WORK/members" | tr -d ' ')"
    sum="$(awk -F: '{ s += $NF } END { print s + 0 }' "$WORK/theirs--count-matches")"
    served="$("$BIN" --server "$ADDR" --json --expr-json "$JSON")" || rc=$?
    [[ "$rc" == "$((docs == 0))" ]] || fail+=" exit=$rc"
    [[ "$(jq '.queries[0].docs_matched' <<< "$served")" == "$docs" ]] || fail+=" docs_matched"
    exact="$(jq '.queries[0] | if has("counts_exact") then .counts_exact else true end' <<< "$served")"
    total="$(jq '.queries[0].total_matches' <<< "$served")"
    [[ "$exact" != true || "$total" == "$sum" ]] || fail+=" total_matches"
    # The flags name a leaf that is nothing but a literal as that literal.
    [[ "$("$BIN" --server "$ADDR" --json "${OURS[@]}" | jq -c "$unnamed")" == "$(jq -c "$unnamed" <<< "$served")" ]] || fail+=" flags-server"
    label="$(jq -r '.queries[0].term' <<< "$served")"
    ours "$WORK/text-l" -l --expr "$label"
    cmp -s "$WORK/ours-l" "$WORK/text-l" || fail+=" text"
    OURS=()
    if [[ -z "$fail" ]]; then
        echo "ok   $name [$label] docs=$docs rg_matches=$sum served_total=$total exact=$exact text=ok"
        OK=$((OK + 1))
    else
        echo "FAIL $name [$label]:$fail (docs=$docs rg_matches=$sum served=$served)"
        for flag in -l -c --count-matches; do diff "$WORK/theirs$flag" "$WORK/ours$flag" | head -5 || true; done
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
}

# One --corpus glob set: -g per argument, after GLOB_FLAGS.
globbed() {
    local g args=() rc=0 src=0 rgrc=0 fail=""
    for g in "$@"; do args+=(-g "$g"); done
    args=(${GLOB_FLAGS[@]+"${GLOB_FLAGS[@]}"} ${args[@]+"${args[@]}"})
    "$BIN" --index "$IDX" -l "${args[@]}" '^' > "$WORK/raw" 2> /dev/null || rc=$?
    LC_ALL=C sort "$WORK/raw" > "$WORK/ours-g"
    "$BIN" --server "$ADDR" -l "${args[@]}" '^' > "$WORK/raw" 2> /dev/null || src=$?
    LC_ALL=C sort "$WORK/raw" > "$WORK/srv-g"
    # No PATH: rg exits 2 only then when the globs exclude every file.
    ( cd "$CORPUS" && rg -a -l "${args[@]}" '^' < /dev/null ) > "$WORK/raw" 2> /dev/null || rgrc=$?
    sed 's|^\./||' "$WORK/raw" | LC_ALL=C sort | LC_ALL=C comm -12 - "$WORK/files" > "$WORK/rg-g"
    [[ "$rc" == "$rgrc" ]] || fail+=" exit=$rc/$rgrc"
    [[ "$src" == "$rc" ]] || fail+=" served-exit=$src"
    cmp -s "$WORK/ours-g" "$WORK/rg-g" || fail+=" files"
    cmp -s "$WORK/ours-g" "$WORK/srv-g" || fail+=" served"
    "$BIN" --index "$IDX" -l "${args[@]}" import > "$WORK/raw" 2> /dev/null || true
    LC_ALL=C sort "$WORK/raw" > "$WORK/ours-l"
    ( cd "$CORPUS" && rg -a -l "${args[@]}" -F import < /dev/null ) > "$WORK/raw" 2> /dev/null || true
    sed 's|^\./||' "$WORK/raw" | LC_ALL=C sort | LC_ALL=C comm -12 - "$WORK/files" > "$WORK/rg-l"
    cmp -s "$WORK/ours-l" "$WORK/rg-l" || fail+=" literal"
    if [[ -z "$fail" ]]; then
        echo "ok   glob [${args[*]}] files=$(wc -l < "$WORK/ours-g" | tr -d ' ') exit=$rc"
        OK=$((OK + 1))
    else
        echo "FAIL glob [${args[*]}]:$fail"
        diff "$WORK/rg-g" "$WORK/ours-g" | head -5 || true
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
}

# One --corpus PATH set from compiler/: globs, then -- and the PATHs. A
# single file PATH also compares -c.
pathset() {
    local globs=() rc=0 src=0 rgrc=0 fail="" p abs rel here="$CORPUS/compiler"
    while [[ "$1" != -- ]]; do globs+=(-g "$1"); shift; done
    shift
    # The manifest's files below each PATH, spelled as printed; without, below here.
    { [[ $# -gt 0 ]] || sed -n 's|^compiler/||p' "$WORK/files"
    for p in "$@"; do
        if [[ -d "$here/$p" ]]; then
            abs="$(cd "$here/$p" && pwd -P)"
        else
            abs="$(cd "$here/$(dirname "$p")" && pwd -P)/$(basename "$p")"
        fi
        rel="${abs#"$(cd "$CORPUS" && pwd -P)"}"
        awk -v r="${rel#/}" -v t="$p" 'BEGIN { s = t ~ /\/$/ ? t : t "/" }
            r == "" { print s $0; next } $0 == r { print t; next }
            index($0, r "/") == 1 { print s substr($0, length(r) + 2) }' "$WORK/files"
    done; } | LC_ALL=C sort -u > "$WORK/spelled"
    local args=(${globs[@]+"${globs[@]}"} '^' "$@")
    local rg_args=(${globs[@]+"${globs[@]}"} -- '^' "$@")
    ( cd "$here" && "$BIN" --index "$IDX" -l "${args[@]}" ) > "$WORK/raw" 2> /dev/null || rc=$?
    LC_ALL=C sort "$WORK/raw" > "$WORK/ours-p"
    ( cd "$here" && "$BIN" --server "$ADDR" -l "${args[@]}" ) > "$WORK/raw" 2> /dev/null || src=$?
    LC_ALL=C sort "$WORK/raw" > "$WORK/srv-p"
    ( cd "$here" && rg -a -l "${rg_args[@]}" < /dev/null ) > "$WORK/raw" 2> /dev/null || rgrc=$?
    LC_ALL=C sort "$WORK/raw" | LC_ALL=C comm -12 - "$WORK/spelled" > "$WORK/rg-p"
    [[ "$rc" == "$rgrc" ]] || fail+=" exit=$rc/$rgrc"
    [[ "$src" == "$rc" ]] || fail+=" served-exit=$src"
    cmp -s "$WORK/ours-p" "$WORK/rg-p" || fail+=" files"
    cmp -s "$WORK/ours-p" "$WORK/srv-p" || fail+=" served"
    if [[ $# == 1 && -f "$here/$1" ]]; then
        local count
        count="$( cd "$here" && rg -a -c "${rg_args[@]}")"
        [[ "$( cd "$here" && "$BIN" --index "$IDX" -c "${args[@]}")" == "$count" ]] || fail+=" -c"
        [[ "$( cd "$here" && "$BIN" --server "$ADDR" -c "${args[@]}")" == "$count" ]] || fail+=" served-c"
    fi
    if [[ -z "$fail" ]]; then
        echo "ok   path [${args[*]}] files=$(wc -l < "$WORK/ours-p" | tr -d ' ') exit=$rc"
        OK=$((OK + 1))
    else
        echo "FAIL path [${args[*]}]:$fail"
        diff "$WORK/rg-p" "$WORK/ours-p" | head -5 || true
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
}

# An index with no tree: from DIR/compiler, -l "$@" local and served as from outside DIR.
unscoped() {
    local fail="" outside
    outside="$("$BIN" --index "$IDX" -l "$@")"
    [[ -n "$outside" ]] || fail+=" empty"
    [[ "$( cd "$CORPUS/compiler" && "$BIN" --index "$IDX" -l "$@")" == "$outside" ]] || fail+=" local"
    [[ "$( cd "$CORPUS/compiler" && "$BIN" --server "$ADDR" -l "$@")" == "$outside" ]] || fail+=" served"
    if [[ -z "$fail" ]]; then
        echo "ok   no tree [$*] files=$(wc -l <<< "$outside" | tr -d ' ')"
        OK=$((OK + 1))
    else
        echo "FAIL no tree [$*]:$fail"
        FAIL=1
        FAILED=$((FAILED + 1))
    fi
}

if [[ -n "$CORPUS_DIR" ]]; then
    IDX="$WORK/index"
    "$BIN" index ${INDEX_FLAGS[@]+"${INDEX_FLAGS[@]}"} --output "$IDX" "$CORPUS" >&2
    manifest_ok "$IDX"
    jq -r '.files[]' "$WORK/manifest" | tr '\n' '\0' > "$WORK/all0"
    echo "corpus=$CORPUS store_docs=$STORE_DOCS files=$(jq '.files | length' "$WORK/manifest")"
    spawn_serve "$IDX" serve SERVER ADDR

    pair and t:HscEnv t:DynFlags
    pair and t:StgTSO 't:StgClosure *'
    pair and 't:StgClosure *' 't:Capability *cap'
    pair and t:pprPanic t:assertPpr
    pair and 't:instance Outputable' 't:import GHC.Types.Name'
    pair and t:mkTyConApp 'r:pprPanic "[^"\n]*"'
    pair and 'r:\{-# INLINE \w+ #-\}' 'r:import GHC\.(Core|Stg|Cmm)\.[\w.]+'
    pair and t:StgToCmm 'r:import GHC\.(Core|Stg|Cmm)\.[\w.]+'
    pair and 't:foreign import ccall' 'r:foreign import ccall (unsafe|safe)'
    pair and t:allocateMightFail 't:instance Outputable'
    pair or t:HscEnv t:DynFlags
    pair or t:zonkTcType t:tcLookupGlobal
    pair or t:debugBelch t:ACQUIRE_LOCK
    pair or t:StgRhsClosure t:StgToCmm
    pair or t:CmmGraph t:StgTSO
    pair or t:pprPanic 'r:pprPanic "[^"\n]*"'
    pair or 'r:stg_\w+_info' 't:StgClosure *'
    pair or t:unsafePerformIO t:HasCallStack
    pair or t:throwGhcException t:pprPanic
    pair or 'r:foreign import ccall (unsafe|safe)' 'r:\{-# INLINE \w+ #-\}'
    # common AND rare
    pair and t:import t:zonkTcType
    pair and t:zonkTcType t:import
    pair and t:the t:tcLookupGlobal
    pair and 'r:-- \|' t:simplifyTop
    pair and t:import 'r:zonkTc\w+'
    pair and t:where t:simplifyTop
    pair and t:module t:tcLookupGlobal

    LC_ALL=C sort <(tr '\0' '\n' < "$WORK/all0") > "$WORK/files"
    GLOB_FLAGS=()
    globbed '*.hs'
    globbed '!*.hs'
    globbed 'compiler/**'
    globbed '!testsuite/**'
    globbed '/compiler/GHC/*.hs'
    globbed '**/GHC/Core/*.hs'
    globbed '*.{c,h}'
    globbed '[A-Z]*.hs'
    globbed 'rts/'
    globbed '!testsuite/'
    globbed '*.hs' '!*Test*'
    globbed '!*' '*.hs'
    globbed '!**/tests/**'
    globbed 'docs/**/*.rst'
    globbed '*.cabal'
    globbed '!*.hs' '!*.c'
    globbed 'Makefile'
    globbed '/README*'
    globbed 'compiler/GHC/Tc/**' '!**/Solver/**'
    globbed '**/Utils/*'
    globbed '#comment' '*.y'
    globbed '*.[ch]'
    globbed 'libraries/base/**' '!libraries/base/src/GHC/**'
    globbed '!/compiler'
    GLOB_FLAGS=(--glob-case-insensitive)
    globbed '*.HS'
    GLOB_FLAGS=(--iglob '*.HS')
    globbed '!*Test*'

    if [[ "$STORE_DOCS" == true ]]; then
        echo "skip PATH sets: this index records no tree"
        unscoped -g '*.cabal' '^'
    else
        pathset 'GHC/*.hs' -- .
        pathset -- GHC/Core
        pathset 'GHC/Core/*.hs' -- ./GHC
        pathset '*.cabal' -- ..
        pathset 'compiler/**' -- ..
        pathset '*.h' -- ../rts/
        pathset -- GHC.hs
        pathset '!GHC' -- .
        pathset --
        pathset 'GHC/*.hs' --
        pathset '/GHC.hs' --
        pathset '**/Core/*.hs' --
        pathset '!GHC' --
        pathset 'compiler/**' --
    fi

    echo "pass $OK / fail $FAILED"
    exit "$FAIL"
fi

CORPUS="$WORK/corpus"
mkdir -p "$CORPUS/sub"
printf 'alpha one\nbeta\nalpha two\ndelta\nepsilon\nzeta\nalpha and alpha\neta\n' > "$CORPUS/a.txt"
printf 'no hits here\n' > "$CORPUS/b.txt"
printf 'first\nalpha in sub\nthird\n' > "$CORPUS/sub/c.txt"
# No trailing newline: rg reports a zero-width match on the last line.
printf 'head\nalpha last' > "$CORPUS/d.txt"
# Mixed case plus the Unicode fold hazards: `-i` on `k` also matches U+212A
# KELVIN SIGN, on `s` also U+017F LATIN SMALL LETTER LONG S.
printf 'Alpha up\nALPHA shout\nalpha down\n' > "$CORPUS/h.txt"
printf 'printk here\nPRINTK there\nprint\xe2\x84\xaa kelvin\ncla\xc5\xbfs longs\n' > "$CORPUS/g.txt"
# Mixed case ACROSS a terminator: the -i x -U cross product.
printf 'Alpha One\nBETA\nalpha one\nbeta\n' > "$CORPUS/i.txt"
# Leading UTF-8 BOM: rg strips it before searching. Three shapes: a BOM
# alone (an empty file to rg), BOM + one line, BOM + CRLF lines.
printf '\xef\xbb\xbf' > "$CORPUS/e1.txt"
printf '\xef\xbb\xbfalpha bom\nsecond line\n' > "$CORPUS/e2.txt"
printf '\xef\xbb\xbfalpha crlf\r\nbeta\r\n' > "$CORPUS/e3.txt"
# Control bytes and no NUL: text to rg.
printf 'alpha \x01\x02\x03 ctl\n' > "$CORPUS/ctl.txt"
# UTF-16 with a BOM: rg decodes it to UTF-8, then strips one more BOM.
{ printf '\xff\xfe'; printf '\xef\xbb\xbfalpha utf16\r\nbeta \xc3\xbc\r\nALPHA up\r\n' | iconv -f UTF-8 -t UTF-16LE; } > "$CORPUS/u.txt"
# Consecutive matching lines: under -U rg prints one block per RUN of them.
printf 'alpha 1\nalpha 2\nzz\nalpha 3\n' > "$CORPUS/f.txt"
# For the stale pass: a skipped binary alone in its directory (replaced by
# text, found once its directory is listed), a directory to rename, a text
# file to turn binary, and a tree to copy in with its mtimes.
mkdir -p "$CORPUS/kb" "$CORPUS/mw" "$WORK/tree/t/deep"
printf 'alpha\0binary\n' > "$CORPUS/kb/k.dat"
printf 'alpha moved\nbeta\n' > "$CORPUS/mw/m.txt"
printf 'alpha text\n' > "$CORPUS/tb.txt"
printf 'alpha deep tree\n' > "$WORK/tree/t/deep/x.txt"
printf 'beta\nalpha y\n' > "$WORK/tree/t/y.txt"
# Ignore files, and files only they tell apart. rg's -g globs override
# ignore rules, so no case's glob matches an ignored file.
mkdir -p "$CORPUS/.git" "$CORPUS/ig" "$CORPUS/ns"
printf 'ig/\n*.gen\n' > "$CORPUS/.gitignore"
printf '!.wl.txt\n' > "$CORPUS/.ignore"
printf 'g.log\n' > "$CORPUS/ns/.gitignore"
printf 'alpha ignored dir\n' > "$CORPUS/ig/x.txt"
printf 'alpha generated\n' > "$CORPUS/s.gen"
printf 'alpha whitelisted\n' > "$CORPUS/.wl.txt"
printf 'alpha nested ignore\n' > "$CORPUS/ns/g.log"
printf 'alpha soon ignored\n' > "$CORPUS/n.md"
# Patterns with a meaning to a regex, and the text that each reads as one.
printf 'a.b\naxb\na+b\nfoo(bar)\n/usr/lib/x\n/a.b/\nC++ code\necho $HOME\nx.unwrap()\nif a || b\narr[0] arr0\nStgClosure *\nfoo upper Foo\nFOO BAR\ncall (Foo) (foo)\n-dash alpha\n' > "$CORPUS/p.txt"
printf 'alpha\nalphabet\nx-alpha\n-alpha\nalpha_1\ncaf\xc3\xa9 alpha\n  alpha  \n\nfoo-\nFoo-Bar\n' > "$CORPUS/w.txt"
# What rg searches when it is a PATH, and an index never holds: a hidden file,
# a binary file (nul.dat, which rg's cases skip), and a symlink.
printf 'alpha hidden\n' > "$CORPUS/.hid"
printf 'alpha\0binary\n' > "$CORPUS/sub/nul.dat"
ln -s a.txt "$CORPUS/link.txt"
# Directories in which rg reads nothing either, so that a search of one is no
# error but finds nothing, as in rg: an empty one, one holding only a hidden
# file, and one holding only a binary file.
mkdir -p "$CORPUS/emptydir" "$CORPUS/onlykeep" "$CORPUS/onlybin"
: > "$CORPUS/onlykeep/.keep"
printf 'alpha\0binary\n' > "$CORPUS/onlybin/nul.dat"
find "$CORPUS" "$WORK/tree" -exec touch -h -t 202001010000 {} +
if [[ "$REMOTE" == true ]]; then
    rm -rf "$CORPUS/.git"
    # The index lives in the tree, and git leaves it out.
    printf '.fmgrep/\n' >> "$CORPUS/.gitignore"
    git -C "$CORPUS" init -q -b main
    git -C "$CORPUS" add -A
    git -C "$CORPUS" commit -q -m fixture
fi

( cd "$CORPUS" && "$BIN" index ${INDEX_FLAGS[@]+"${INDEX_FLAGS[@]}"} ) >&2
manifest_ok "$CORPUS/.fmgrep"

start_server() {
    spawn_serve "$CORPUS" serve SERVER ADDR
}
[[ "$SERVE" == true ]] && start_server
if [[ "$REMOTE" == true ]]; then
    # manifest_ok just wrote the manifest of $CORPUS/.fmgrep.
    grep -q '"commit":{"vcs":"git"' "$WORK/manifest" ||
        { echo "the index records no served commit" >&2; exit 2; }
    REMOTE_SERVER=""
    REMOTE_ADDR=""
    spawn_serve "$CORPUS" serve REMOTE_SERVER REMOTE_ADDR
    stop_remote() {
        "$BIN" --server "$REMOTE_ADDR" --shutdown > /dev/null 2>&1 || kill "$REMOTE_SERVER" 2> /dev/null || true
        wait "$REMOTE_SERVER" 2> /dev/null || true
    }
    trap 'stop_remote; stop_server; stop_daemon; rm -rf "$WORK"' EXIT
    # The clone lies inside another repository whose .gitignore holds
    # patterns for the fixture's files: neither rg nor the client reads
    # it, as both stop at the top of the clone. Its .ignore holds only
    # the path of the clone, which matches nothing below the clone.
    git init -q -b main "$WORK/outer"
    printf '*.txt\n*.md\n*.gen\n/client/\n' > "$WORK/outer/.gitignore"
    printf '!/client/\n' > "$WORK/outer/.ignore"
    git clone -q "$CORPUS" "$WORK/outer/client"
    # Every case runs in the clone, through the server; rg runs there too.
    CORPUS="$WORK/outer/client"
    export FMGREP_SERVER="$REMOTE_ADDR"
    echo "remote: server $REMOTE_ADDR, client $CORPUS"
fi

cases() {

check default          ""                ""
check default-context  "-C 1"            "-C 1"
check heading          "--heading -n"    "--heading -n"
check no-heading       "--no-heading -n" "--no-heading -n"
check no-line-number   "--heading -N"    "--heading -N"
check count-lines      "-c"              "-c"
check count-matches    "--count-matches" "--count-matches"
check files-with-match "-l"              "-l"
check only-matching    "--heading -n -o" "--heading -n -o"
check after-1          "--heading -n -A 1" "--heading -n -A 1"
check before-1         "--heading -n -B 1" "--heading -n -B 1"
check context-2        "--heading -n -C 2" "--heading -n -C 2"
check color-always     "--heading -n --color always" "--heading -n --color always"
check color-no-heading "--no-heading -n --color always" "--no-heading -n --color always"
check color-count      "-c --color always"          "-c --color always"
check context-0        "--heading -n -C 0"          "--heading -n -C 0"
check context-no-head  "--no-heading -n -C 1"       "--no-heading -n -C 1"
check context-no-num   "--no-heading -N -C 1"       "--no-heading -N -C 1"
check only-no-heading  "-o --no-heading -n"         "--no-heading -n -o"
check only-context     "--heading -n -o -C 1"       "--heading -n -o -C 1"
check regex-lines      "--heading -n"       "--heading -n"                'alpha \w+'
check regex-only       "--heading -n -o"    "--heading -n -o"             'alpha \w+'

# -i: the fixture terms carry no metachar, so they are the same question for
# a regex and a literal. The last two pin the Unicode fold classes.
for term in alpha ALPHA Alpha printk PRINTK class; do
    check "ci-lines       [$term]" "--heading -n -i"    "--heading -n -i"    "$term"
    check "ci-only        [$term]" "--heading -n -i -o" "--heading -n -i -o" "$term"
    check "ci-count       [$term]" "-i -c"              "-c -i"              "$term"
    check "ci-countm      [$term]" "-i --count-matches" "--count-matches -i" "$term"
    check "ci-files       [$term]" "-i -l"              "-l -i"              "$term"
done
check ci-regex-lines   "--heading -n -i"    "--heading -n -i"             'alpha \w+'
check ci-regex-only    "--heading -n -i -o" "--heading -n -i -o"          'ALPHA \w+'

# -w and -x: rg's word and line rules, over every output and pattern kind. A
# pattern that starts or ends with a non-word character needs only a
# non-word character, or the edge, on that side; the empty pattern is a
# match of every word boundary.
for flag in -w -x; do
    for term in alpha -alpha 'alpha\w*' 'foo-' '\w+' ''; do
        check "word-lines   [$flag $term]" "--heading -n $flag"    "--heading -n $flag"    "$term"
        check "word-only    [$flag $term]" "--heading -n -o $flag" "--heading -n -o $flag" "$term"
        check "word-count   [$flag $term]" "-c $flag"              "-c $flag"              "$term"
        check "word-countm  [$flag $term]" "--count-matches $flag" "--count-matches $flag" "$term"
        check "word-files   [$flag $term]" "-l $flag"              "-l $flag"              "$term"
        check "word-context [$flag $term]" "--heading -n -C 1 $flag" "--heading -n -C 1 $flag" "$term"
    done
    check "word-ci      [$flag ALPHA]" "--heading -n -i $flag"  "--heading -n -i $flag" ALPHA
    check "word-ci-only [$flag FOO-BAR]" "--heading -n -o -i $flag" "--heading -n -o -i $flag" 'FOO-BAR'
    check "word-fixed   [$flag a.b]"  "--heading -n -F $flag"   "--heading -n -F $flag" 'a.b'
    check "word-fixed   [$flag foo-]" "--heading -n -F $flag"   "--heading -n -F $flag" 'foo-'
    check "word-multi   [$flag alpha one\nbeta]" "--heading -n -U $flag" "--heading -n -U $flag" 'alpha one\nbeta'
    check_e "word-e     [$flag -e alpha -e beta]" "--heading -n $flag -e alpha -e beta" "--heading -n $flag -e alpha -e beta"
    check_e "word-e-fix [$flag -e a.b -e foo-]" "--heading -n -F $flag -e a.b -e foo-" "--heading -n -F $flag -e a.b -e foo-"
done
# The last of -w and -x wins.
check "word-then-line" "--heading -n -w -x" "--heading -n -w -x" alpha
check "line-then-word" "--heading -n -x -w" "--heading -n -x -w" alpha
check_flags "word-and [-w --and alpha beta]" "--heading -n -w" "--heading -n -w" and t:alpha t:beta
check_flags "word-or  [-w --or alpha zeta]"  "-l -w" "-l -w" or t:alpha t:zeta
check_flags "line-or  [-x --or alpha beta]"  "--heading -n -x" "--heading -n -x" or t:alpha t:beta
check_expr "word-expr [-w alpha AND /\w+ one/]" "--heading -n -w" "--heading -n -w" 'and{' t:alpha 'r:\w+ one' '}'
check_expr "line-expr [-x alpha OR beta]" "-l -x" "-l -x" 'or{' t:alpha t:beta '}'

# -i x -U: the multiline test runs on the FOLDED pattern, so a term reaches
# rg's multiline core under -i exactly where it does without it.
for pat in 'alpha one\nbeta' 'ALPHA ONE\nBETA' '\nBeta' 'alpha\z' 'PRINTK' '(?s)alpha.*\z'; do
    check "ci-multi-lines [$pat]" "--heading -n -i -U"    "--heading -n -i -U"      "$pat"
    check "ci-multi-only  [$pat]" "--heading -n -i -U -o" "--heading -n -i -U -o"   "$pat"
    check "ci-multi-count [$pat]" "-i -U -c"              "-i -U -c"                "$pat"
    check "ci-multi-countm[$pat]" "-i -U --count-matches" "-i -U --count-matches"   "$pat"
    check "ci-multi-files [$pat]" "-i -U -l"              "-i -U -l"                "$pat"
done
# A bare term holding a terminator: -U lifts the refusal, -i folds it.
check ci-multi-fixed   "--heading -n -i -U -F"      "-i -U -F --heading -n"       'ALPHA ONE
beta'
check ci-multi-bare    "--heading -n -i -U"         "-i -U --heading -n"          'ALPHA ONE
beta'

# A leading BOM never shows in the text, the columns or the counts.
for pat in '^alpha' 'alpha' '^' '$'; do
    check "bom-lines      [$pat]" "--heading -n"    "--heading -n"     "$pat"
    check "bom-only       [$pat]" "--heading -n -o" "--heading -n -o"  "$pat"
    check "bom-count      [$pat]" "-c"              "-c"               "$pat"
    check "bom-countm     [$pat]" "--count-matches" "--count-matches"  "$pat"
    check "bom-files      [$pat]" "-l"              "-l"               "$pat"
done

# Zero-width matches, including the unterminated last line of d.txt.
for pat in '$' 'a*$' '^' 'x*' 'x$'; do
    check "eol-lines      [$pat]" "--heading -n"    "--heading -n"     "$pat"
    check "eol-only       [$pat]" "--heading -n -o" "--heading -n -o"  "$pat"
    check "eol-count      [$pat]" "-c"              "-c"               "$pat"
    check "eol-countm     [$pat]" "--count-matches" "--count-matches"  "$pat"
    check "eol-files      [$pat]" "-l"              "-l"               "$pat"
    check "eol-context    [$pat]" "--heading -n -C 1" "--heading -n -C 1" "$pat"
done

# -U/--multiline. rg only searches whole documents when the pattern can hold
# a terminator (a \n in a literal or class, or any anchor); every other term
# keeps the line scan even under -U, so both paths are checked here.
for pat in 'alpha one\nbeta' '\nbeta' 'head\nalpha last' 'alpha last\z' 'alpha[^x]*\nzz' 'alpha 1\n' 'a\n?' '(?s)$' '(?s)alpha.*\z'; do
    check "multi-lines    [$pat]" "--heading -n -U"    "--heading -n -U"       "$pat"
    check "multi-only     [$pat]" "--heading -n -U -o" "--heading -n -U -o"    "$pat"
    check "multi-count    [$pat]" "-U -c"              "-U -c"                 "$pat"
    check "multi-countm   [$pat]" "-U --count-matches" "-U --count-matches"    "$pat"
    check "multi-files    [$pat]" "-U -l"              "-U -l"                 "$pat"
    check "multi-context  [$pat]" "--heading -n -U -C 1" "--heading -n -U -C 1"  "$pat"
    check "multi-color    [$pat]" "--heading -n -U --color always" "--heading -n -U --color always" "$pat"
    check "multi-flat     [$pat]" "-U --no-heading -N" "--no-heading -N -U"    "$pat"
done

# The same terms under -U that rg keeps on its line scan, plus the anchored
# ones, which take the multiline path and merge adjacent matched lines.
for pat in 'alpha' '^alpha' 'alpha$' 'x*' '$'; do
    check "multi-line-core[$pat]" "--heading -n -U"    "--heading -n -U"       "$pat"
    check "multi-lc-only  [$pat]" "--heading -n -U -o" "--heading -n -U -o"    "$pat"
    check "multi-lc-count [$pat]" "-U -c"              "-U -c"                 "$pat"
    check "multi-lc-countm[$pat]" "-U --count-matches" "-U --count-matches"    "$pat"
    check "multi-lc-ctx   [$pat]" "--heading -n -U -C 1" "--heading -n -U -C 1"  "$pat"
done

# Anchorless / short-anchor patterns: the automaton candidate route.
for pat in '[a-z]+ha' '(alp|bet)a' 'al[a-z]{3}'; do
    check "auto-lines     [$pat]" "--heading -n"    "--heading -n"     "$pat"
    check "auto-only      [$pat]" "--heading -n -o" "--heading -n -o"  "$pat"
    check "auto-count     [$pat]" "-c"              "-c"               "$pat"
    check "auto-countm    [$pat]" "--count-matches" "--count-matches"  "$pat"
    check "auto-files     [$pat]" "-l"              "-l"               "$pat"
done
# The same route under -U, where the plan follows the multiline flags.
check auto-multi       "--heading -n -U" "--heading -n -U"   '[a-z]+ 1\n[a-z]+ 2'
check auto-multi-only  "--heading -n -U -o" "--heading -n -U -o" '[a-z]+ 1\n[a-z]+ 2'

# --multiline-dotall: `.` spans the terminator only with it.
for pat in 'one.beta' 'alpha.*zz'; do
    check "dotall-lines   [$pat]" "--heading -n -U --multiline-dotall" "--heading -n -U --multiline-dotall" "$pat"
    check "dotall-only    [$pat]" "--heading -n -U --multiline-dotall -o" "--heading -n -U --multiline-dotall -o" "$pat"
    check "dotall-off     [$pat]" "--heading -n -U"       "--heading -n -U"    "$pat"
done

# A PATTERN is a regex, as in rg: metacharacters, slashes, the empty pattern.
for pat in 'a.b' 'a|alpha' '^foo' 'foo$' 'x+b' 'a\.b' '\w+\(' 'C\+\+' '\$HOME' 'a \|\| b' 'arr\[0\]' \
    '[a-c]x' '/usr/' '/a.b/' '/a\.b/' 'StgClosure \*' '(?i)FOO' ''; do
    check "regex-lines    [$pat]" "--heading -n"    "--heading -n"    "$pat"
    check "regex-count    [$pat]" "-c"              "-c"              "$pat"
    check "regex-countm   [$pat]" "--count-matches" "--count-matches" "$pat"
    check "regex-files    [$pat]" "-l"              "-l"              "$pat"
    check "regex-only     [$pat]" "--heading -n -o" "--heading -n -o" "$pat"
done
# A pattern that needs a NUL is refused as rg refuses it (binary detection
# makes one impossible to match); a class or an alternative loses the NUL.
# rg runs without -a here: its binary detection is what refuses them.
RG_COMMON=(--sort path)
for pat in '\x00' 'a\x00b' '[\x00]' '\x00*' '\x00a|b'; do
    refused "nul-error      [$pat]" "-n" "-n" "$pat"
    refused "nul-error-c    [$pat]" "-c" "-c" "$pat"
done
for pat in 'a|\x00' '[\x00-\x01]' '[^a]\x01?'; do
    check "nul-class      [$pat]" "--heading -n" "--heading -n" "$pat"
    check "nul-class-c    [$pat]" "-c"           "-c"           "$pat"
done
RG_COMMON=(-a --sort path)
# A pattern that does not compile: exit 2 and nothing on stdout, in every mode.
# The search stops before it reads the file that turned binary.
for pat in 'foo(' '[a' '*a' 'a{2' 'a\' '(?P<n>' 'x{2,1}' '(a)\1' '\p{Nope}'; do
    refused "regex-error    [$pat]" "-n" "-n" "$pat"
    refused "regex-error-l  [$pat]" "-l" "-l" "$pat"
    refused "regex-error-c  [$pat]" "-c" "-c" "$pat"
done
# -F: every character is itself, in every mode, with -i and across lines.
for pat in 'foo(' 'a.b' 'a+b' 'C++' 'x.unwrap()' '/a.b/' 'a || b' '$HOME' 'arr[0]' 'StgClosure *' '' alpha; do
    check "fixed-lines    [$pat]" "--heading -n -F"    "--heading -n -F"    "$pat"
    check "fixed-count    [$pat]" "-F -c"              "-F -c"              "$pat"
    check "fixed-countm   [$pat]" "-F --count-matches" "-F --count-matches" "$pat"
    check "fixed-files    [$pat]" "-F -l"              "-F -l"              "$pat"
    check "fixed-only     [$pat]" "--heading -n -F -o" "--heading -n -F -o" "$pat"
    check "fixed-ci       [$pat]" "--heading -n -F -i" "--heading -n -F -i" "$pat"
done
check fixed-multi      "--heading -n -F -U"         "--heading -n -F -U"          'alpha one
beta'
check fixed-multi-ci   "--heading -n -F -U -i"      "--heading -n -F -U -i"       'ALPHA ONE
beta'
check ci-regex-dot     "--heading -n -i"            "--heading -n -i"             'A.B'
refused ci-regex-error "-i -n"                      "-i -n"                       'FOO('
check ci-fixed-paren   "--heading -n -i -F"         "--heading -n -i -F"          'FOO('
check ci-empty         "-i -c"                      "-i -c"                       ''
# -s, -S and -i: the last of them wins; smart case reads the pattern as rg does.
for flags in -s -i -S "-i -s" "-s -i" "-i -S" "-S -i" "-s -S" "-S -s"; do
    for pat in alpha Alpha ALPHA 'alpha \w+' 'Alpha \w+' '\w+ shout' '[A-Z]lpha' 'a.pha' 'A.pha' '\p{Lu}lpha' 'a\.b' 'A\.b'; do
        check "case [$flags] [$pat]" "--heading -n $flags" "--heading -n $flags" "$pat"
    done
done
# An inline flag beats -i and smart case: (?-i) keeps the case it is given,
# as a pattern, as a leaf of --and and --or, and as a leaf of --expr.
for flags in -i -S "-i -S" -s; do
    for pat in '(?-i)FOO' '(?-i)foo' '\((?-i)f' '(?-i:FOO) BAR' '(?i)foo' 'foo (?-i)Foo'; do
        check "inline-flag [$flags] [$pat]" "--heading -n $flags" "--heading -n $flags" "$pat"
    done
done
check_flags "inline-and [-i (?-i)FOO BAR]" "--heading -n -i" "--heading -n -i" and 'r:(?-i)FOO' 'r:BAR'
check_flags "inline-or  [-i (?-i)FOO zeta]" "-l -i" "-l -i" or 'r:(?-i)FOO' 'r:zeta'
check_expr "expr-inline [-i (?-i)FOO AND BAR]" "--heading -n -i" "--heading -n -i" 'and{' 'r:(?-i)FOO' 'r:BAR' '}'
# A class is no literal, even of one letter: under -i the sides of
# [a--A] fold to one set and leave none; smart case reads [a--\p{Lu}] so.
for flags in -s -i -S; do
    for pat in '[a--A]' '[k--\x{212A}]' '[a--\p{Lu}]' '[^\x00-`b-\x{10FFFF}]' '[a&&A]' '[a~~A]' '[a]'; do
        check "class-op [$flags] [$pat]" "--heading -n $flags" "--heading -n $flags" "$pat"
    done
done
check_flags "class-op-and [-i [a--A] alpha]" "--heading -n -i" "--heading -n -i" and 'r:[a--A]' 'r:alpha'
check_flags "class-op-or  [-i [a--A] zeta]"  "-l -i" "-l -i" or 'r:[a--A]' 'r:zeta'
check_expr "expr-class-op [-i /[a--A]/ OR zeta]" "--heading -n -i" "--heading -n -i" 'or{' 'r:[a--A]' t:zeta '}'
for flags in "-S -F" "-F -i" "-i -F -s" "-S -F -i" "-F -s -S"; do
    for pat in alpha Alpha 'alpha one' 'Alpha up' 'a.b' 'A.b'; do
        check "case-fixed [$flags] [$pat]" "--heading -n $flags" "--heading -n $flags" "$pat"
    done
done

# Expressions: AND, OR, nesting, regex leaves, an empty intersection.
expr_cases "alpha AND beta"                'and{' t:alpha t:beta '}'
expr_cases "alpha OR printk"               'or{' t:alpha t:printk '}'
expr_cases "alpha AND /\w+ one/"           'and{' t:alpha 'r:\w+ one' '}'
expr_cases "(alpha AND beta) OR head"      'or{' 'and{' t:alpha t:beta '}' t:head '}'
expr_cases "alpha AND (beta OR /^z+$/)"    'and{' t:alpha 'or{' t:beta 'r:^z+$' '}' '}'
expr_cases "zeta AND first"                'and{' t:zeta t:first '}'
expr_cases "bom AND /crlf$/ OR sub"        'or{' 'and{' t:bom 'r:crlf$' '}' t:sub '}'
check_expr "expr-ci-lines  [ALPHA AND one]"      "--heading -n -i" "--heading -n -i" 'and{' t:ALPHA t:one '}'
check_expr "expr-ci-files  [ALPHA AND one]"      "-i -l" "-l -i"           'and{' t:ALPHA t:one '}'
check_expr "expr-ci-count  [printk OR /KELVIN/]" "-i -c" "-c -i"           'or{' t:printk r:KELVIN '}'
check_expr "expr-multi     [/alpha one\nbeta/ OR zz]" "--heading -n -U" "--heading -n -U" 'or{' 'r:alpha one\nbeta' t:zz '}'
check_expr "expr-multi-files [/alpha 1\n/ AND 3]"     "-U -l" "-U -l"      'and{' 'r:alpha 1\n' t:3 '}'

# --and / --or: the same truth through the term flags.
flag_cases "--and -e alpha -e beta"            ""        and t:alpha t:beta
flag_cases "--or -e alpha -e printk"           ""        or t:alpha t:printk
flag_cases "--and -e alpha -e /\w+ one/"       ""        and t:alpha 'r:\w+ one'
flag_cases "--or -e alpha -e beta -e head"     ""        or t:alpha t:beta t:head
flag_cases "--and -e zeta -e first"            ""        and t:zeta t:first
flag_cases "--and -e 'alpha \w+' -e beta"      ""        and 'r:alpha \w+' r:beta
flag_cases "--and -e alpha -e be+ta"           ""        and t:alpha r:be+ta
FIXED=-F flag_cases "-F --or -e alpha -e printk"   ""        or t:alpha t:printk
check_flags "flags-ci-lines [--and -e ALPHA -e one]"          "--heading -n -i" "--heading -n -i" and t:ALPHA t:one
check_flags "flags-ci-files [--and -e ALPHA -e one]"          "-i -l" "-l -i"           and t:ALPHA t:one
check_flags "flags-multi    [--or -e /alpha one\nbeta/ -e zz]" "--heading -n -U" "--heading -n -U" or 'r:alpha one\nbeta' t:zz

# -g, --iglob and PATHs; from the root, then from sub/ with and without PATHs.
filtered "glob-txt      " "-g *.txt"                  "-g *.txt"                  . tb
filtered "glob-not-sub  " "-g !sub"                   "-g !sub"                   . tb
filtered "glob-sub-tree " "-g sub/**"                 "-g sub/**"
filtered "glob-anchored " "-g /*.txt"                 "-g /*.txt"                 . tb
filtered "glob-last-wins" "-g !*.txt -g a.txt"        "-g !*.txt -g a.txt"
filtered "glob-none     " "-g a.txt -g !*.txt"        "-g a.txt -g !*.txt"        ""
filtered "iglob         " "--iglob H.TXT"             "--iglob H.TXT"
filtered "glob-ci       " "--glob-case-insensitive -g SUB/**" "--glob-case-insensitive -g SUB/**"
filtered "iglob-last    " "--iglob *.TXT -g !*.txt"   "--iglob *.TXT -g !*.txt"   . tb
filtered "glob-dir-only " "-g !mw/"                   "-g !mw/"                   . tb
pathed "path-dot      " ""            "."
pathed "path-files    " ""            "../a.txt ../h.txt"
pathed "path-up       " ""            ".." tb
pathed "path-glob-dir " "-g !sub"     "."
pathed "path-file-glob" "-g !*.txt"   "../a.txt ../b.txt"
pathed "path-file     " ""            "../a.txt"
pathed "path-dot-slash" ""            "./"
pathed "path-up-slash " ""            "../sub/"
pathed "path-up-anchor" "-g sub/**"   ".."
pathed "path-up-base  " "-g *.txt"    ".." tb
pathed "path-up-no-sub" "-g !sub"     ".." tb
pathed "path-dot-root " "-g /c.txt"   "."
pathed "path-file-dir " ""            "../h.txt ."
pathed "path-overlap  " "-g !../sub/*" "../sub ."
pathed "path-ovl-file " "-g !*.txt"    "../sub c.txt"
pathed "cwd-plain     " ""             ""
pathed "cwd-glob-base " "-g *.txt"     ""
pathed "cwd-glob-root " "-g /c.txt"    ""
pathed "cwd-glob-up   " "-g sub/**"    ""
pathed "cwd-not-c     " "-g !c.txt"    ""
pathed "cwd-no-t      " "-g !t"        ""
alone "one-file       " ""                ""
alone "one-file-count " "-c"              "-c"
alone "one-file-countm" "--count-matches" "--count-matches"
alone "one-file-flat  " "--no-heading -n" "--no-heading -n"
alone "one-file-ctx   " "--heading -n -C 1" "--heading -n -C 1"
alone "one-file-only  " "--heading -n -o" "--heading -n -o"
alone "cwd-count      " "-c"              "-c"                ""
alone "cwd-countm     " "--count-matches" "--count-matches"   ""
alone "cwd-flat       " "--no-heading -n" "--no-heading -n"   ""
alone "cwd-ctx        " "--heading -n -C 1" "--heading -n -C 1" ""
alone "cwd-only       " "--heading -n -o" "--heading -n -o"   ""

# -e gives the patterns, as in rg: several are one search of any of them, and
# every positional is a PATH. Both tools get the same flags. A pattern may
# start with a hyphen; --regexp= is the empty pattern.
for mode in "--heading -n" "--no-heading -n" -c --count-matches -l "--heading -n -o" "--heading -n -C 1" \
    "--no-heading -N" "--heading -n --color always"; do
    check_e "e-two [$mode]"       "$mode -e alpha -e beta"      "$mode -e alpha -e beta"
    check_e "e-regex [$mode]"     "$mode -e a.b -e x+b"         "$mode -e a.b -e x+b"
    check_e "e-one [$mode]"       "$mode -e alpha"              "$mode -e alpha"
done
for pat in "-e alpha -e alpha" "-e -dash" "-e al -e alpha" "-e alpha -e al" "--regexp=alpha -e beta" \
    "-ealpha -ebeta" "-e alpha --regexp=" "--regexp= --regexp=" "-e \\w+two -e ^foo" "-e (?i)FOO -e x"; do
    check_e "e-lines [$pat]" "--heading -n $pat" "--heading -n $pat"
    check_e "e-count [$pat]" "-c $pat"           "-c $pat"
    check_e "e-only  [$pat]" "-o --no-heading -n $pat" "-o --no-heading -n $pat"
done
for pat in "-e a.b -e foo(" "-e FOO -e ALPHA" "-e a.b -e (a)"; do
    check_e "e-fixed [$pat]" "-F --heading -n $pat" "-F --heading -n $pat"
    check_e "e-fixed-ci [$pat]" "-F -i --no-heading -n $pat" "-F -i --no-heading -n $pat"
done
for flags in -i -s -S "-i -s" "-S -i"; do
    check_e "e-case [$flags]" "--heading -n $flags -e alpha -e Beta" "--heading -n $flags -e alpha -e Beta"
    check_e "e-case-up [$flags]" "--heading -n $flags -e ALPHA -e Beta" "--heading -n $flags -e ALPHA -e Beta"
done
check_e e-multi        "--heading -n -U -e one\\nbeta -e zz" "--heading -n -U -e one\\nbeta -e zz"
check_e e-multi-ci     "--heading -n -U -i -e ONE\\nBETA -e zz" "--heading -n -U -i -e ONE\\nBETA -e zz"
check_e e-multi-count  "-U -c -e one\\nbeta -e zz" "-U -c -e one\\nbeta -e zz"
# A pattern that does not compile fails the search, whichever -e it is.
for pat in "-e foo( -e alpha" "-e alpha -e a{2" "-e alpha -e (a)\\1"; do
    EONLY=1 refused "e-error [$pat]" "-n $pat" "-n $pat"
    EONLY=1 refused "e-error-c [$pat]" "-c $pat" "-c $pat"
done
# Searches that read no tb.txt, which turned binary, warn of one file fewer.
NOTB=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
WANT=$NOTB
PATHS="a.txt sub"
RG_PATHS="a.txt sub"
check_e "e-paths [a.txt sub]" "--heading -n -e alpha -e beta" "--heading -n -e alpha -e beta"
check_e "e-paths-l [a.txt sub]" "-l -e alpha -e beta" "-l -e alpha -e beta"
PATHS="-- a.txt"
RG_PATHS="-- a.txt"
check_e "e-dashdash-path" "-n -e alpha -e beta" "-n -e alpha -e beta"
PATHS=""
RG_PATHS=.
WANT=""
pathed_e() {
    AT=/sub
    PATHS="$3"
    RG_HERE=1
    [[ "${4:-}" == tb ]] || WANT=$((WARNINGS > 0 ? WARNINGS - 1 : 0))
    check_e "$1 [lines]" "--heading -n $2" "--heading -n $2"
    check_e "$1 [-l]" "-l $2" "-l $2"
    AT=""
    PATHS=""
    RG_HERE=""
    WANT=""
}
pathed_e "e-sub-file    " "-e alpha -e beta" "../a.txt"
pathed_e "e-sub-files   " "-e alpha -e beta" "../a.txt ../h.txt"
pathed_e "e-sub-dot     " "-e alpha -e beta" "."
pathed_e "e-sub-glob    " "-g !*.txt -e alpha -e beta" "../sub c.txt"
pathed_e "e-sub-cwd     " "-e alpha -e beta" ""

# A PATH that does not exist: rg prints its error, searches the other PATHs
# and exits 2. Both tools get the same words, from sub/ and from the root.
# Nothing is searched when no PATH exists, so such a search warns of nothing.
pathed "missing-last   " ""  "../a.txt nosuch"
pathed "missing-first  " ""  "nosuch ../a.txt"
pathed "missing-between" ""  "../a.txt nosuch ../h.txt"
pathed "missing-two    " ""  "nosuch nope ../a.txt"
pathed "missing-dir    " ""  "../a.txt ../nosuch/dir/"
pathed "missing-glob   " "-g *.txt" "../a.txt nosuch"
pathed_e "e-missing     " "-e alpha -e beta" "../a.txt nosuch"
WANT=0 pathed "missing-only   " ""  "nosuch" tb
WANT=0 pathed "missing-all    " ""  "nosuch nope" tb
WANT=0 pathed_e "e-missing-only" "-e alpha -e beta" "nosuch" tb
PATHS="a.txt nosuch"
RG_PATHS="a.txt nosuch"
WANT=$NOTB
check missing-root     "--heading -n" "--heading -n"
check missing-root-l   "-l"           "-l"
check missing-root-c   "-c"           "-c"
PATHS=""
RG_PATHS=.
WANT=""
# The word after -- is the pattern, and a hyphen starts it.
check dash-pattern      "-n" "-n" "-dash"
PATHS="a.txt"
RG_PATHS="a.txt"
WANT=$NOTB
check dash-pattern-path "-n" "-n" "-dash"
PATHS=""
RG_PATHS=.
WANT=""
# A PATH that exists and that the index lacks is an error, ours alone: rg
# searches it. Our lines and exit 2 are rg's over the other PATHs. The
# directories are given so that rg prints their files' names as ours does.
# A directory in which rg finds nothing is no error, and exits 1 as rg does,
# alone or beside a directory that has lines.
pathed "empty-dir      " "" "../emptydir"
pathed "empty-hidden   " "" "../onlykeep"
pathed "empty-binary   " "" "../onlybin"
pathed "empty-and-dir  " "" "../emptydir ../onlybin ../sub"
unindexed "unindexed-hidden" "-n --no-heading" "sub" ".hid"
unindexed "unindexed-binary" "-n --no-heading" "sub" "sub/nul.dat"
unindexed "unindexed-link  " "-n --no-heading" "sub" "link.txt"
unindexed "unindexed-count " "-c" "sub" ".hid"
unindexed "unindexed-files " "-l" "sub" ".hid"
unindexed "unindexed-only  " "" "" ".hid"
unindexed "unindexed-two   " "-n --no-heading" "sub" ".hid link.txt"
[[ ! -e "$CORPUS/ig" ]] || unindexed "unindexed-ignored" "-n --no-heading" "sub" "ig"
[[ ! -e "$CORPUS/ig" ]] || unindexed "unindexed-ignored-l" "-l" "sub" "ig"
}


cases
if [[ "$STORE_DOCS" == false || "$REMOTE" == true ]]; then
    PASS="[stale] "
    WARNINGS=4
    # Through a server, the client searches what changed: nothing is stale.
    [[ "$REMOTE" == true ]] && WARNINGS=0
    printf 'alpha new\nbeta\nalpha two alpha\nalpha\nzeta\n' > "$CORPUS/a.txt"
    printf 'no hits here\nbut alpha now\n' > "$CORPUS/b.txt"
    rm -f "$CORPUS/d.txt"
    # Added files: at the root, in a new directory, one binary (skipped;
    # rg runs with -a, so it is excluded there), and one deleted again.
    printf 'alpha added\nbeta\nalpha and alpha\n' > "$CORPUS/ab.txt"
    mkdir -p "$CORPUS/new/deep"
    printf 'first\nalpha deep\n' > "$CORPUS/new/deep/n.txt"
    printf 'alpha\0binary\n' > "$CORPUS/bin.dat"
    printf 'alpha gone\n' > "$CORPUS/gone.txt"
    # tb.txt turned binary: excluded, warned.
    printf 'alpha new sub\n' > "$CORPUS/sub/new.txt"
    cp -Rp "$WORK/tree/t" "$CORPUS/sub/t"
    printf 'alpha now text\n' > "$CORPUS/kb/k.tmp" && mv -f "$CORPUS/kb/k.tmp" "$CORPUS/kb/k.dat"
    printf 'alpha\0now binary\n' > "$CORPUS/tb.txt"
    # u.txt rewritten as UTF-16BE, and a UTF-16 file added.
    { printf '\xfe\xff'; printf 'alpha be\nbeta\n' | iconv -f UTF-8 -t UTF-16BE; } > "$CORPUS/u.txt"
    { printf '\xff\xfe'; printf 'alpha added utf16\n' | iconv -f UTF-8 -t UTF-16LE; } > "$CORPUS/ub.txt"
    mv "$CORPUS/mw" "$CORPUS/mv2"
    # Edited in place: s.gen comes back, n.md goes without a warning.
    if [[ "$REMOTE" == true ]]; then
        # Below the top, so that the client searches ns/ and the server
        # the rest: the top's would make the client search every file.
        printf 'g.log\n*.md\n' > "$CORPUS/ns/.gitignore"
        printf 'alpha hidden md\n' > "$CORPUS/ns/new.md"
        printf 'alpha kept\n' > "$CORPUS/ns/keep.txt"
        mkdir -p "$CORPUS/ig"
    else
        printf 'ig/\nn.md\n' > "$CORPUS/.gitignore"
    fi
    printf 'alpha never seen\n' > "$CORPUS/ig/new.txt"
    RG_SKIP=(--iglob '!bin.dat' --iglob '!tb.txt' --iglob '!nul.dat')
    # One query sees gone.txt added; the cases see it deleted.
    if [[ -n "$ADDR" && -n "$DAEMON" ]]; then
        ( cd "$CORPUS" && "$BIN" --server "$ADDR" -c -- alpha ) > /dev/null
    fi
    rm -f "$CORPUS/gone.txt"
    if [[ -n "$ADDR" && -z "$DAEMON" ]]; then
        echo "note: no watchman; serving the stale tree from a new --no-watch server"
        stop_server
        start_server
    fi
    cases
fi

if [[ "$SERVE" == true ]]; then
    echo "pass $OK / fail $FAILED / served $SERVED"
elif [[ "$REMOTE" == true ]]; then
    echo "pass $OK / fail $FAILED (through the server, from a clone)"
else
    echo "pass $OK / fail $FAILED"
fi
exit "$FAIL"
