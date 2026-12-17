"""Force a conflict on one member while another writes on a real FUSE overlay."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import errno
import json
import os
from pathlib import Path
import re
import signal
import sqlite3
import subprocess as sp
import sys
import tempfile
import time

WRITER = """
import errno, os, sys, time
from pathlib import Path
name, sync = sys.argv[1], Path(sys.argv[2])
with open(name, 'wb', buffering=0) as f:
    if name == 'bad':
        while not (sync / 'good').exists():
            time.sleep(.001)
    for i in range(200):
        if i == 1:
            (sync / name).touch()
            while not (sync / 'go').exists():
                time.sleep(.001)
        try:
            offset = (i+1)*4096 if name == 'good' else 0
            n = os.pwrite(f.fileno(), bytes([i])*4096, offset)
            assert name == 'good' and n == 4096
        except OSError as e:
            assert name == 'bad' and e.errno == errno.EIO, e
    os.fsync(f.fileno())
"""


def run(exe, enabled):
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        (root / "base").mkdir()
        (root / "mnt").mkdir()
        env = dict(os.environ, HOME=work, XDG_STATE_HOME=work + "/state",
                   AGENTFS_WRITE_BATCH_STATS="1", AGENTFS_WRITE_BATCH=str(int(enabled)))

        def cli(*args):
            return sp.check_output([exe, *args], cwd=root, env=env, timeout=30)

        cli("init", "demo", "--base", root / "base")
        cli("exec", "demo", sys.executable, "-c", "open('seed','wb').write(b'blocked')")
        db = root / ".agentfs/demo.db"
        with closing(sqlite3.connect(db)) as conn:
            conn.execute("CREATE UNIQUE INDEX inject ON fs_data(chunk_index)")
            conn.commit()
        stat = db.stat()
        record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}/{stat.st_dev}-{stat.st_ino}.json")
        p = sp.Popen([exe, "mount", "-f", "demo", "mnt"], cwd=root, env=env,
                     stderr=sp.PIPE, text=True)
        try:
            for _ in range(500):
                if record.exists() and (root / "mnt").is_mount():
                    break
                if p.poll() is not None:
                    raise RuntimeError(p.stderr.read())
                time.sleep(.01)
            else:
                raise TimeoutError("mount")
            with ThreadPoolExecutor(2) as pool:
                jobs = [pool.submit(cli, "join", "--name", name, "demo", sys.executable,
                                    "-c", WRITER, name, work) for name in ("good", "bad")]
                try:
                    for _ in range(500):
                        if (root / "good").exists() and (root / "bad").exists():
                            break
                        time.sleep(.01)
                    else:
                        raise TimeoutError("member startup")
                    # Both writers have issued a request. Pause only this test
                    # mount so both next writes are queued before it resumes.
                    p.send_signal(signal.SIGSTOP)
                    (root / "go").touch()
                    time.sleep(.05)
                finally:
                    p.send_signal(signal.SIGCONT)
                    (root / "go").touch()
                for job in jobs:
                    job.result()
        finally:
            p.terminate()
            try:
                _, log = p.communicate(timeout=10)
            except sp.TimeoutExpired:
                p.kill()
                p.wait()
                sp.run(["fusermount3", "-uz", root / "mnt"], check=True)
                raise
        assert p.returncode == 0, log
        counts = json.loads(re.search(r"batch counts (\[.*\])", log)[1])
        assert (counts[2] > 0) == enabled, counts
        assert sum(i*c for i, c in enumerate(counts)) == 400, counts
        data = b"\0"*4096 + b"".join(bytes([i])*4096 for i in range(200))
        assert cli("fs", "demo", "cat", "/good") == data
        assert cli("fs", "demo", "cat", "/bad") == b""
        assert cli("fs", "demo", "cat", "/seed") == b"blocked"
        page = json.loads(cli("events", "demo", "--format", "json", "--limit", "1000"))
        rows = [event for event in page["items"] if event["op"] == "WRITE"]
        assert len(rows) == 400 and not page["gaps"]
        for name in ("bad", "good"):
            events = [row for row in rows if row["name"] == name]
            assert len(events) == 200
            for i, row in enumerate(events):
                assert row["path"] == name
                assert row["offset"] == (0 if name == "bad" else (i+1)*4096)
                assert row["errno"] == (errno.EIO if name == "bad" else 0)
                assert row["written_bytes"] == (0 if name == "bad" else 4096)
        print("PASS isolated outcomes and member attribution", counts)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("enable assertions")
    for enabled in (True, False):
        run(Path(sys.argv[1]).resolve(), enabled)
