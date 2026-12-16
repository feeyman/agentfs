#!/usr/bin/env bash
# Usage: bash test-live-diff.sh /path/to/agentfs [previous-agentfs]
set -euo pipefail
exe=$(realpath "$1")
old=$(realpath "${2:-$1}")
work=$(mktemp -d)
export work HOME="$work/home" TMPDIR="$work/tmp"
cd "$work"
mkdir -p "$HOME" "$TMPDIR" 'base project' mnt
base="$work/base project"
echo initial > "$base/README"
echo old > "$base/delete-me"
"$old" init demo --base "$base"
db="$work/.agentfs/demo.db"
ln -s "$db" alias.db
cleanup() {
  touch "$work/end"
  if mountpoint -q mnt; then fusermount3 -uz "$work/mnt"; fi
  if [[ -n "${watcher:-}" ]]; then kill "$watcher" 2>/dev/null || true; fi
  if [[ -n "${pid:-}" ]]; then wait "$pid" || true; fi
}
trap cleanup EXIT
wait_line() {
  for _ in {1..120}; do
    if grep -Fqx "$1" "$2" 2>/dev/null; then return; fi
    sleep .05
  done
  cat "$2" >&2 || true
  return 1
}
timeout 45 "$exe" exec demo bash -ec '
  touch "$work/ready"
  until test -e "$work/go"; do sleep .05; done
  echo updated > README
  mkdir folder
  echo hello > "folder/new file"
  rm delete-me
  ln -s README link
  touch "$work/changed"
  until test -e "$work/stress"; do sleep .05; done
  for i in {1..100}; do echo "$i" > "folder/$i"; sleep .005; done
  touch "$work/complete"
  until test -e "$work/end"; do sleep .05; done
' >session.out 2>session.err &
pid=$!
for _ in {1..100}; do test ! -e ready || break; sleep .05; done
test -e ready
"$exe" diff --live "$db" | grep -Fx 'No changes'
"$exe" diff --live --watch --interval 1 "$db" > watch.out 2>watch.err &
watcher=$!
wait_line 'No changes' watch.out
touch go
wait_line 'A f /folder/new file' watch.out
"$exe" diff --live alias.db > live.out
cat live.out
for expected in 'A d /folder' 'A f /folder/new file' 'A l /link' 'M f /README' 'D f /delete-me'; do
  grep -Fxq "$expected" live.out
done
"$exe" diff demo --live | cmp - live.out
touch stress
for _ in {1..10}; do
  "$exe" diff --live "$db" > concurrent.out
  grep -Fxq 'M f /README' concurrent.out
done
wait_line 'A f /folder/100' watch.out
"$exe" diff --live "$db" > final.live
test -e complete
touch end
wait "$pid"; unset pid
wait "$watcher"; unset watcher
grep -F 'Live session ended' watch.err
! grep -i 'unmount failed' session.err session.out || exit 1
"$exe" diff "$db" > final.normal
cmp final.live final.normal
"$old" diff "$db" > final.prev
cmp final.normal final.prev
test "$(cat "$base/README")" = initial
test -e "$base/delete-me"
test ! -e "$base/folder"
if "$exe" diff --live "$db" 2> inactive.err; then exit 1; fi
grep -Fq 'No live overlay session' inactive.err
if "$exe" diff --watch "$db" 2>usage; then exit 1; fi
if "$exe" diff --live --watch --interval 0 "$db" 2>usage; then exit 1; fi
echo "OK: concurrent exec, watch, id and symlink, A/M/D, 100 writes, exact diff, unchanged base"
timeout 20 "$exe" mount --foreground --allow-root "$db" "$work/mnt" >mount.log 2>&1 &
pid=$!
for _ in {1..100}; do mountpoint -q mnt && break; sleep .05; done
mountpoint -q mnt
echo second > mnt/from-mount
"$exe" diff --live "$db" | grep -Fx 'A f /from-mount'
"$exe" diff --live --watch demo > mount-watch.out 2>mount-watch.err &
watcher=$!
wait_line 'A f /from-mount' mount-watch.out
kill -INT "$watcher"
wait "$watcher"; unset watcher
kill -0 "$pid"
fusermount3 -u "$work/mnt"
wait "$pid"; unset pid
test ! -e "$base/from-mount"
! grep -Fq "$work/" /proc/self/mountinfo || exit 1
echo "OK: foreground mount, monitor interrupt, no residual mounts"
trap - EXIT
cd /
rm -rf -- "$work"
