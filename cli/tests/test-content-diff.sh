#!/usr/bin/env bash
# Linux integration test. Pass the built binary and optionally a fix2 binary.
set -euo pipefail
exe=$(realpath "$1")
older=$(realpath "${2:-$1}")
work=$(mktemp -d)
export HOME="$work/home" TMPDIR="$work/tmp" work
mkdir "$HOME" "$TMPDIR"
cd "$work"
cleanup() {
    touch "$work/stop"
    if [[ -n "${watcher:-}" ]]; then kill "$watcher" 2>/dev/null || true; fi
    if [[ -n "${pid:-}" ]]; then wait "$pid" || true; fi
    if ! grep -Fq "$work/" /proc/self/mountinfo; then
        cd /
        python3 -c 'import os,shutil; shutil.rmtree(os.environ["work"])'
    fi
}
trap cleanup EXIT
wait_for() {
    for _ in {1..160}; do
        if grep -Fq -- "$1" "$2" 2>/dev/null; then return; fi
        sleep 0.05
    done
    cat session.err watch.err watch.out >&2 || true
    echo "Missing $1 in $2" >&2
    return 1
}
mkdir base
printf 'one\ntwo\n' >base/modified
printf 'keep\n' >base/read-only
printf 'gone\n' >base/delete
"$older" init demo --base "$work/base"
db="$PWD/.agentfs/demo.db"
timeout 55 "$exe" exec "$db" bash -ec '
    cat read-only >/dev/null
    printf "one\nsix\n" >modified
    unlink delete
    mkdir -p .git/hooks .agentfs nested/.git
    echo hidden > .git/hooks/hook
    echo hidden > nested/.git/file
    echo hidden > .agentfs/noise
    echo visible > .gitignore
    echo before > "nested/new file"
    ln -s /does/not/exist dangling
    printf "x\000y" > binary
    touch empty
    echo ready > "$work/ready"
    until test -e "$work/go"; do sleep .05; done
    echo after > "nested/new file"
    until test -e "$work/remove"; do sleep .05; done
    unlink "nested/new file"
    until test -e "$work/stop"; do sleep .05; done
' >session.out 2>session.err &
pid=$!
wait_for ready ready
"$older" diff --live "$db" >fast
grep -Fq 'M f /read-only' fast
filters=(--exclude .git --exclude .agentfs)
"$exe" diff --live --content demo "${filters[@]}" >content
if grep -Eq 'read-only|/\.git/|/\.agentfs/' content; then exit 1; fi
grep -Fx 'A f /.gitignore' content
grep -Fx 'D f /delete' content
grep -Fx 'A l /dangling' content
grep -Fx 'M f /modified' content
"$exe" diff --live --stat --patch --file /modified --file delete "$db" >details
grep -F '8 -> 8 bytes    +1 -1' details
grep -Fx -- '-two' details
grep -Fx -- '+six' details
grep -Fx -- '-gone' details
if grep -Fq 'nested' details; then exit 1; fi
"$exe" diff --live --patch --file binary demo | grep -F 'Binary or large files'
"$exe" diff --live --file read-only demo | grep -Fx 'No changes'
"$exe" diff --live --watch --since-last --interval 1 --file 'nested/new file' "$db" >watch.out 2>watch.err &
watcher=$!
wait_for 'Baseline captured' watch.out
touch go
wait_for '+after' watch.out
grep -Fx -- '-before' watch.out
touch remove
wait_for '-after' watch.out
grep -Fx '+++ /dev/null' watch.out
"$exe" diff --live --stat --patch demo "${filters[@]}" >live
touch stop
wait "$pid"; unset pid
wait "$watcher"; unset watcher
"$exe" diff --stat --patch demo "${filters[@]}" >offline
cmp live offline
test "$(cat base/delete)" = gone
test "$(tail -1 base/modified)" = two
test ! -e base/nested
if "$exe" diff --since-last demo 2>/dev/null; then exit 1; fi
if "$exe" diff --file ../outside demo 2>/dev/null; then exit 1; fi
echo 'OK: content, stats, patch, watch snapshots, filters, binary, symlinks, live/offline parity'
