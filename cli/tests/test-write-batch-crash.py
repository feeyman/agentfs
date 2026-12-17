"""Kill only a disposable foreground AgentFS mount and check all acknowledged blocks."""
from concurrent.futures import ThreadPoolExecutor
import errno
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import threading
import time

def crash(exe, threshold):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        base = root / 'base'
        base.mkdir()
        mount = root / 'mnt'
        mount.mkdir()
        env = dict(os.environ, HOME=tmp, XDG_STATE_HOME=tmp+'/state', AGENTFS_WRITE_BATCH='1')
        def cli(*args):
            return sp.check_output([exe, *args], cwd=root, env=env, timeout=30)
        cli('init','demo','--base',base)
        p = sp.Popen([exe,'mount','-f','demo','mnt'], cwd=root, env=env)
        n = 8
        ack = [0]*n
        ready = threading.Barrier(n)
        kill = threading.Event()
        def block(i, j):
            return (i*10000+j+1).to_bytes(4,'little')*1024
        def write(i):
            f = open(mount / str(i), 'wb', buffering=0)
            try:
                ready.wait(timeout=10)
                for j in range(10000):
                    try:
                        written = f.write(block(i,j))
                        assert written == 4096
                    except OSError as e:
                        if not kill.is_set() or e.errno not in (errno.EIO, errno.ENOTCONN, errno.ECONNABORTED):
                            raise
                        return
                    ack[i] += 1
                    if sum(ack) >= threshold:
                        kill.set()
            finally:
                try:
                    f.close()
                except OSError as e:
                    if not kill.is_set() or e.errno not in (errno.EIO, errno.ENOTCONN, errno.ECONNABORTED):
                        raise
        try:
            for _ in range(500):
                if mount.is_mount():
                    break
                assert p.poll() is None
                time.sleep(.01)
            else:
                raise TimeoutError('mount')
            with ThreadPoolExecutor(n) as pool:
                jobs = [pool.submit(write,i) for i in range(n)]
                reached = kill.wait(timeout=15)
                p.kill()
                assert p.wait(timeout=10) == -9
                for job in jobs:
                    job.result()
                assert reached
        finally:
            if p.poll() is None:
                p.kill()
                p.wait(timeout=10)
            sp.run(['fusermount3','-uz',mount],check=True)
        assert min(ack) > 0
        for i,count in enumerate(ack):
            data = cli('fs','demo','cat','/'+str(i))
            # Each thread had at most one additional request awaiting a reply.
            assert len(data) in (count*4096,(count+1)*4096), (i, count, len(data))
            assert data == b''.join(block(i,j) for j in range(len(data)//4096))
        assert json.loads(cli('events','demo','--format','json'))['status'] == 'incomplete'
        # Reopen through the normal recovery path while this DB still owns its inode.
        cli("exec", "demo", "true")
        print('PASS', threshold, sum(ack), flush=True)

if __name__ == '__main__':
    if not __debug__:
        sys.exit('enable assertions')
    for i in range(10):
        crash(Path(sys.argv[1]).resolve(), 128+i*103)
