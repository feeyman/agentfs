#!/usr/bin/env bash
# Usage: bash test-watch-pager.sh <viewer> [fix3-or-newer host]
set -euo pipefail
export viewer=$(realpath "$1")
export host=$(realpath "${2:-$1}")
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
printf 'old value\n-- tricky header\n' >base/aaa.txt
"$host" init sample --base "$work/base"
timeout 60 "$host" exec "$DB" bash -ec '
    seq -f "new %03g" 400 > aaa.txt
    for n in {01..39}; do echo hello > "file$n"; done
    mkdir .git
    echo ignore > .git/internal
    touch "$work/ready"
    until test -e "$work/stop"; do
        if test -e "$work/edit" && ! test -e "$work/edited"; then
            echo updated >file01
            touch "$work/edited"
        fi
        sleep .05
    done
' &
pid=$!
for _ in {1..150}; do test ! -e ready || break; sleep .05; done
test -e ready
python3 - <<'PY'
import os, pty, fcntl, signal, subprocess, termios, time, select, struct, re
from pathlib import Path
cmd = [os.environ['viewer'], 'diff', '--live', '--watch', '--interval', '1', os.environ['DB']]
os.environ['TERM'] = 'xterm-256color'
os.environ.pop('NO_COLOR', None)

def size(rows,cols):
    fcntl.ioctl(master,termios.TIOCSWINSZ,struct.pack('HHHH',rows,cols,0,0))

def start(*args):
    global proc,master,slave,original
    master,slave = pty.openpty()
    size(24,80)
    original = termios.tcgetattr(slave)
    proc = subprocess.Popen(cmd+list(args),stdin=slave,stdout=slave,stderr=slave)

def expect(token,key=b''):
    if key: os.write(master,key)
    deadline = time.monotonic()+5
    text = b''
    while time.monotonic() < deadline:
        if select.select([master],[],[],.1)[0]:
            text += os.read(master,65536)
            if token.encode() in text:
                return text.split(b'\x1b[2J\x1b[H')[-1].decode().replace('\r','')
        if proc.poll() is not None:
            break
    raise AssertionError((token,text[-1500:]))

def finish(key=b'q'):
    if key: os.write(master,key)
    assert proc.wait(timeout=4)==0
    assert termios.tcgetattr(slave)==original
    os.close(master)
    os.close(slave)

try:
    start('--stat')
    first = expect('Files 1-17/40')
    print(first)
    assert '40 files changed, 439 insertions(+), 2 deletions(-)' in first
    assert 'file17' in expect('Files 18-34/40',b'\x1b[6~')
    assert 'file39' in expect('Files 35-40/40',b'f')
    expect('Files 18-34/40',b'\x1b[5~')
    expect('Files 19-35/40',b'\x1b[B')
    expect('Files 18-34/40',b'\x1b[A')
    expect('Files 18-34/40',b' ')
    patch = expect('Rows 1-21/',b'p')
    print(patch)
    assert '[PAUSED]' in patch and '.git/' not in patch
    assert '\x1b[0;9;91mold value\x1b[0m' in patch and '- DEL     2' in patch
    assert '+ ADD     1' in patch and '\x1b[1;92m' in patch
    assert 'File 1/40  aaa.txt' in expect('Rows 22-42/',b'f')
    expect('Rows 406-426/',b'n')
    expect('Rows 1-21/',b'N')
    expect('Rows 22-42/',b'f')
    expect('Rows 1-21/',b'b')
    expect('Files 18-34/40',b'p')
    size(14,65)
    proc.send_signal(signal.SIGWINCH)
    expect('Files 18-24/40')
    expect('Files 34-40/40',b'G')
    expect('Files 1-7/40',b'g')
    finish()
    if 'events' in subprocess.check_output([os.environ['host'], '--help'], text=True):
        start('--stat','--by-agent','--file','aaa.txt')
        grouped = expect('Files 1-1/1')
        assert 'AGENT' in grouped and 'aaa.txt' in grouped and 'bash' in grouped, grouped
        expect('Rows 1-21/', b'p')
        assert 'AGENT' in expect('Files 1-1/1', b'p')
        finish()
    start('--patch','--file','aaa.txt','--no-strike')
    first = expect('Rows 1-21/405')
    assert 'old value' in first and '9;91m' not in first
    expect('Rows 22-42/405',b'f')
    assert 'new 400' in expect('Rows 385-405/405',b'G')
    expect('Rows 385-405/405')
    finish(b'\x03')
    start('--stat','--since-last','--file','file01')
    expect('Baseline captured')
    expect('[PAUSED]',b' ')
    Path('edit').touch()
    time.sleep(1.25)
    assert Path('edited').exists()
    expect('Files 1-1/1',b' ')
    expect('Files 1-1/1')
    changed = expect('Rows 1-5/5',b'p')
    assert 'hello' in changed and 'updated' in changed
    proc.terminate()
    finish(b'')
    text = subprocess.check_output([cmd[0],'diff','--live','--patch','--file','aaa.txt',cmd[-1]])
    assert b'\x1b' not in text and b'-old value\n--- tricky header\n+new 001' in text
    assert text.endswith(b'+new 400\n')
    print('OK: pagination, 400 additions, ANSI, resizing, pause, since-last, cleanup and redirection')
finally:
    if proc.poll() is None:
        proc.terminate()
        proc.wait(timeout=4)
PY
