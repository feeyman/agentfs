#!/usr/bin/env bash
# Run with the fix6 binary on Linux with /dev/fuse.
set -euo pipefail
exe=$(realpath "$1")
work=$(mktemp -d)
cd "$work"
export HOME="$work" work
mkdir base mnt
echo original >base/file
sha256sum base/file >checksum
cleanup() {
    touch stop
    if mountpoint -q mnt; then fusermount3 -uz mnt; fi
    wait || true
    if ! mountpoint -q mnt; then cd /; rm -rf "$work"; fi
}
trap cleanup EXIT
"$exe" init demo --base "$work/base"
db="$work/.agentfs/demo.db"
"$exe" mount --foreground "$db" "$work/mnt" >mount.log 2>&1 &
pid=$!
for _ in {1..100}; do mountpoint -q mnt && break; sleep .05; done
mountpoint -q mnt || { cat mount.log; exit 1; }
(cd mnt && echo shared >file)
(cd mnt && test "$(cat file)" = shared)
sha256sum -c checksum
fusermount3 -u mnt
wait "$pid"
echo 'PASS shared manual mount and unchanged BASE'
timeout 15 "$exe" exec "$db" sh -ec 'touch "$work/ready"; until test -f "$work/stop"; do sleep .05; done' &
pid=$!
for _ in {1..100}; do test -f ready && break; sleep .05; done
test -f ready
if timeout 5 "$exe" exec "$db" true >second.log 2>&1; then exit 1; fi
grep -F 'File is locked by another process' second.log
touch stop
wait "$pid"
echo 'PASS reproduced independent exec lock conflict'
