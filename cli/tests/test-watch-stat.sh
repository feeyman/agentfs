#!/usr/bin/env bash
# Usage: bash test-watch-stat.sh <viewer> [fix3-or-newer host]
set -euo pipefail
export viewer=$(realpath "$1")
host=$(realpath "${2:-$1}")
work=$(mktemp -d)
cd "$work"
export work HOME="$work/home" TMPDIR="$work/tmp" DB="$work/.agentfs/sample.db"
mkdir base home tmp
cleanup() {
    touch "$work/stop"
    if [[ -n "${pid:-}" ]]; then wait "$pid" || true; fi
    if ! grep -Fq "$work/" /proc/self/mountinfo; then
        cd /
        python3 -c 'import os,shutil; shutil.rmtree(os.environ["work"])'
    fi
}
trap cleanup EXIT
printf 'old\n%.0s' {1..12} > base/README.md
"$host" init sample --base "$work/base"
timeout 35 "$host" exec "$DB" bash -ec '
python3 - <<"PY"
from pathlib import Path
def create(name, lines, size):
    file = Path(name)
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_bytes(b"x\n"*(lines-1)+b"y"*(size-2*lines+1)+b"\n")
create(".gitignore", 8, 128)
create("ceph-vs-juicefs.md", 125, 4300)
create("ceph_health_check.sh", 236, 8806)
create("README.md", 32, 2150)
create("output/result.txt", 10, 512)
create(".git/hooks/post-update.sample", 5, 200)
create(".agentfs/cache", 5, 123)
PY
touch "$work/ready"
until test -e "$work/stop"; do sleep .1; done
' &
pid=$!
for _ in {1..150}; do test ! -e ready || break; sleep .05; done
test -e ready
script -qefc 'stty rows 24 cols 80; exec timeout --preserve-status -s INT 1 "$viewer" diff --live --watch --stat "$DB"' /dev/null >screen
tr -d '\r' <screen | sed 's/\x1b\[[0-9;]*[JHm]//g' >plain
cat plain
grep -Eq '^Live diff  [0-9:]+  every 2s  Ctrl\+C to stop  \[base\]$' plain
grep -Fxq 'STATUS  FILE                       SIZE       ADDED    DELETED' plain
grep -Fxq 'A       .gitignore                 128 B         +8         -0' plain
grep -Fxq '5 files changed, 411 insertions(+), 12 deletions(-)' plain
if grep -Eq 'DB:|Base:|\.git/|\.agentfs/| -> ' plain; then exit 1; fi
timeout --preserve-status -s INT 1 "$viewer" diff --live --watch --stat --all "$DB" >all
grep -Fq '.git/hooks/post-update.sample' all
grep -Fq '.agentfs/cache' all
grep -Fq '7 files changed, 421 insertions(+), 12 deletions(-)' all
echo 'OK: live statistics in a PTY and --all opt-in'
