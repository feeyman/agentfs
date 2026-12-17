"""Compare two AgentFS binaries on a Linux FUSE overlay. Only touches temporary DBs."""
from concurrent.futures import ThreadPoolExecutor
import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess as sp
import sys
import tempfile
import time

WRITER = """
from concurrent.futures import ThreadPoolExecutor
import json, os, sys, threading, time
n = int(sys.argv[1])
idle = open('idle', 'wb') if sys.argv[2] == 'idle' else None
start = []
barrier = threading.Barrier(n, action=lambda: start.append(time.perf_counter_ns()))
def write(i):
    samples = []
    with open(str(i), 'wb', buffering=0) as f:
        blocks = [(i*1200+j).to_bytes(4,'little') * 1024 for j in range(1200//n)]
        barrier.wait(timeout=10)
        for block in blocks:
            t = time.perf_counter_ns()
            written = f.write(block)
            assert written == len(block)
            samples.append(time.perf_counter_ns()-t)
        os.fsync(f.fileno())
        return samples, time.perf_counter_ns()
with ThreadPoolExecutor(n) as pool:
    results = list(pool.map(write, range(n)))
elapsed = (max(end for _, end in results)-start[0])/1e6
lat = sorted(t for samples, _ in results for t in samples)
print(json.dumps([elapsed, lat[1139]/1000]))
"""

MEMBER = """
import json, os, sys, time
from pathlib import Path
i, n = map(int,sys.argv[1:3])
root = Path(sys.argv[3])
blocks = [(i*1200+j).to_bytes(4,'little') * 1024 for j in range(1200//n)]
lat = []
with open(str(i),'wb',buffering=0) as f:
    (root / f'ready-{i}').touch()
    while not (root / 'go').exists():
        time.sleep(.0002)
    start = time.perf_counter_ns()
    for block in blocks:
        t = time.perf_counter_ns()
        written = f.write(block)
        assert written == len(block)
        lat.append(time.perf_counter_ns()-t)
    os.fsync(f.fileno())
    end = time.perf_counter_ns()
print(json.dumps([start,end,lat]))
"""


def members_run(cli, root, n):
    def member(i):
        return json.loads(cli('join','--name',f'bench-{i}','demo',sys.executable,
                              '-c',MEMBER,str(i),str(n),str(root)))
    with ThreadPoolExecutor(n) as pool:
        jobs = [pool.submit(member,i) for i in range(n)]
        try:
            for _ in range(1000):
                if len(list(root.glob("ready-*"))) == n:
                    break
                time.sleep(.01)
            else:
                raise TimeoutError('member startup')
        finally:
            (root / 'go').touch()
        rows = [job.result() for job in jobs]
    elapsed = (max(r[1] for r in rows) - min(r[0] for r in rows))/1e6
    lat = sorted(t for row in rows for t in row[2])
    return elapsed, lat[1139]/1000


def bench(exe, n, candidate, members, idle):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        base = root / 'base'
        base.mkdir()
        mount = root / 'mnt'
        mount.mkdir()
        env = dict(os.environ, HOME=tmp, XDG_STATE_HOME=tmp+'/state',
                   AGENTFS_WRITE_BATCH=str(int(candidate)), AGENTFS_WRITE_BATCH_STATS="1")
        def cli(*args):
            return sp.check_output([exe, *args], cwd=root, env=env, timeout=30)
        cli('init', 'demo', '--base', base)
        db = (root/'.agentfs/demo.db').stat()
        record = Path(f'/tmp/agentfs-workspaces-{os.geteuid()}/{db.st_dev}-{db.st_ino}.json')
        p = sp.Popen([exe,'mount','-f','demo','mnt'], cwd=root, env=env,
                     stdout=sp.DEVNULL, stderr=sp.PIPE, text=True)
        try:
            for _ in range(500):
                if record.exists() and mount.is_mount():
                    break
                if p.poll() is not None:
                    raise RuntimeError(p.stderr.read())
                time.sleep(.01)
            else:
                raise TimeoutError('mount')
            if members:
                elapsed, p95 = members_run(cli, root, n)
            else:
                elapsed, p95 = json.loads(cli('join','--name','bench','demo',
                                              sys.executable,'-c',WRITER,str(n),'idle' if idle else 'normal'))
        finally:
            p.terminate()
            try:
                _, err = p.communicate(timeout=10)
            except sp.TimeoutExpired:
                p.kill()
                p.wait()
                sp.run(['fusermount3','-uz',mount], check=True)
                raise
        assert p.returncode == 0, err
        counts = re.search(r'batch counts (\[.*\])', err)
        tx = 1200
        if candidate:
            assert counts, err
            hist = json.loads(counts[1])
            assert sum(i*v for i,v in enumerate(hist)) == 1200, hist
            tx = sum(hist)
        expected = {(str(i), j*4096) for i in range(n) for j in range(1200//n)}
        for log in (root/'state').rglob('*.jsonl'):
            for line in log.read_text().splitlines():
                event = json.loads(line)
                if event['op'] == 'WRITE':
                    name = f"bench-{event['path']}" if members else "bench"
                    assert event['name'] == name and event['errno'] == 0, event
                    assert event['written_bytes'] == 4096, event
                    expected.remove((event['path'],event['offset']))
        assert not expected, len(expected)
        for i in range(n):
            data = b''.join((i*1200+j).to_bytes(4,'little') * 1024 for j in range(1200//n))
            assert cli('fs','demo','cat','/'+str(i)) == data
        return [round(elapsed,2), p95, tx]

if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('baseline',type=Path)
    parser.add_argument('candidate',type=Path)
    parser.add_argument('--rounds',type=int,default=9)
    parser.add_argument('--batch-baseline', action='store_true', help='enable batching on both versions')
    workload = parser.add_mutually_exclusive_group()
    workload.add_argument('--idle',action='store_true',help='single writer plus an idle open file')
    workload.add_argument('--members',action='store_true',help='three distinct join clients')
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error('enable assertions and use a positive round count')
    writers = [3] if args.members else [1,2,4,8]
    for n in ([1] if args.idle else writers):
        samples = [[],[]]
        for r in range(args.rounds):
            for mode in [r%2,1-r%2]:
                row = bench([args.baseline,args.candidate][mode].resolve(),n,mode or args.batch_baseline,args.members,args.idle)
                samples[mode].append(row)
                print(n, r, mode, *row,flush=True)
        for mode, rows in enumerate(samples):
            print('median', n, mode, *map(statistics.median,zip(*rows)), flush=True)
