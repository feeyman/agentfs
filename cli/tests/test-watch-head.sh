#!/usr/bin/env bash
# Usage: bash test-watch-head.sh <viewer> [fix3-or-newer host]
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
"$host" init sample --base "$work/base"
timeout 55 "$host" exec "$DB" bash -ec '
    mkdir tests
    printf "header\nexpect_rc old1\nexpect_rc old2\nexpect_rc old3\nfooter\n" > tests/run_tests.sh
    echo unchanged > visible.txt
    printf "one\ntwo\n" > obsolete
    git init -q
    touch "$work/init"
    until test -e "$work/commit"; do test ! -e "$work/stop" || exit 0; sleep .05; done
    git add tests/run_tests.sh visible.txt obsolete
    git -c user.name=Test -c user.email=test@example.invalid commit -qm Initial
    printf "header\ncheck_rc new1\ncheck_rc new2\nfooter\n" > tests/run_tests.sh
    unlink obsolete
    echo added > untracked
    git diff --numstat HEAD > "$work/numstat"
    git rev-parse --short=8 HEAD > "$work/rev1"
    touch "$work/ready"
    until test -e "$work/again"; do test ! -e "$work/stop" || exit 0; sleep .05; done
    git add -A
    git -c user.name=Test -c user.email=test@example.invalid commit -qm Second
    git rev-parse --short=8 HEAD > "$work/rev2"
    touch "$work/done"
    until test -e "$work/stop"; do sleep .05; done
' &
pid=$!
for _ in {1..160}; do test ! -e init || break; sleep .05; done
test -e init
if "$viewer" diff --live --stat --against head "$DB" 2>err; then exit 1; fi
grep -F 'no commit yet' err
if "$viewer" diff --live --watch --stat --since-last --against head "$DB" 2>err; then exit 1; fi
grep -F 'cannot be used' err
python3 - <<'PY'
import os,pty,fcntl,subprocess,termios,time,select,struct,re
from pathlib import Path
cmd=[os.environ['viewer'],'diff','--live',os.environ['DB']]
master,slave=pty.openpty()
fcntl.ioctl(master,termios.TIOCSWINSZ,struct.pack('HHHH',24,100,0,0))
os.environ['TERM']='xterm-256color'
os.environ.pop('NO_COLOR',None)
proc=subprocess.Popen(cmd+['--watch','--stat','--interval','1'],stdin=slave,stdout=slave,stderr=slave)
def wait_for(path):
    for _ in range(160):
        if Path(path).exists(): return
        time.sleep(.05)
    raise AssertionError(path)
def expect(*tokens,key=b''):
    if key: os.write(master,key)
    deadline=time.monotonic()+6
    text=b''
    while time.monotonic()<deadline:
        if select.select([master],[],[],.1)[0]:
            text+=os.read(master,65536)
            screen=text.split(b'\x1b[2J\x1b[H')[-1]
            if all(t.encode() in screen for t in tokens):
                return re.sub(r'\x1b\[[0-9;]*m','',screen.decode().replace('\r',''))
        if proc.poll() is not None: break
    raise AssertionError((tokens,text[-1500:]))
try:
    expect('[base]','Files 1-3/3')
    Path('commit').touch()
    wait_for('ready')
    git = Path('numstat').read_text()
    print(git)
    assert '2\t3\ttests/run_tests.sh' in git and '0\t2\tobsolete' in git
    head='Git HEAD '+Path('rev1').read_text().strip()
    text=expect(head,'Files 1-3/3','5 deletions(-)')
    print(text)
    assert re.search(r'M +tests/run_tests.sh +42 B +\+2 +-3',text)
    assert re.search(r'D +obsolete +0 B +\+0 +-2',text)
    assert re.search(r'A +untracked +6 B +\+1 +-0',text)
    assert 'visible.txt' not in text and '.git/' not in text
    expect('[PAUSED]',head,'Files 1-3/3',key=b' ')
    patch=expect('[PAUSED]',head,'- DEL','expect_rc old3','+ ADD','check_rc new2','p stat',key=b'p')
    print(patch)
    for flags,want in [
        (['--stat','--against','base','--file','tests'],b'+4 -0'),
        (['--stat','--against','head','--exclude','obsolete'],b'+2 -3'),
        (['--patch','--against','head','--file','tests'],b'-expect_rc old3'),
    ]:
        report=subprocess.check_output(cmd+flags)
        assert want in report and b'obsolete' not in report and b'\x1b' not in report,report
    Path('again').touch()
    wait_for('done')
    expect('[PAUSED]',head,'5 deletions(-)',key=b'p')
    expect('Git HEAD '+Path('rev2').read_text().strip(),'No changes',key=b' ')
    os.write(master,b'q')
    assert proc.wait(timeout=4)==0
finally:
    if proc.poll() is None:
        proc.terminate()
        proc.wait(timeout=4)
PY
test ! -e base/.git
test ! -e base/tests
echo 'OK: Git HEAD, unborn branch, +2/-3, full deletion, pause, patch, filters, second commit and base override'
