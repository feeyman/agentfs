"""Compare the instrumented fix7.1 with the fix8 event collector on real FUSE."""
import os
import sys
import json
import time
import subprocess as sp
import tempfile
from pathlib import Path

exe = Path(sys.argv[1]).resolve()
probe = "--probe" in sys.argv
writer = """
import threading, os, time, sys, mmap
f = open('shared', 'w+b', buffering=0)
def write():
    print(threading.get_native_id(), flush=True)
    os.write(f.fileno(), b'x')
    os.fsync(f.fileno())
write()
thread=threading.Thread(target=write)
thread.start()
thread.join()
pid = os.fork()
if not pid:
    write()
    os._exit(0)
assert os.waitpid(pid,0)[1] == 0
t=time.monotonic()
for _ in range(1000):
    os.write(f.fileno(), b'x')
os.fsync(f.fileno())
print('elapsed_ms', round(1000*(time.monotonic()-t),2))
with mmap.mmap(f.fileno(),0) as region:
    region[0]=120
    region.flush()
"""


def run(mode, work):
    env = dict(os.environ, HOME=work, XDG_STATE_HOME=work + "/state", AGENTFS_PROBE_MODE=mode)

    def cli(*args):
        return sp.check_output([exe, *args], cwd=work, env=env, timeout=20, text=True)

    base, mount, log = [Path(work, i) for i in ("base", "mnt", "trace")]
    base.mkdir()
    mount.mkdir()
    cli("init", "demo", "--base", base)
    with log.open("w") as fd:
        p = sp.Popen([exe, "mount", "--foreground", "demo", mount], env=env, cwd=work, stderr=fd)
    try:
        db = Path(work, ".agentfs/demo.db").stat()
        record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}/{db.st_dev}-{db.st_ino}.json")
        for _ in range(200):
            if record.exists():
                break
            assert p.poll() is None, log.read_text()
            time.sleep(.025)
        assert record.exists()
        direct, thread, child, elapsed = cli("join", "--name", "alpha", "demo", sys.executable,
                                             "-c", writer).splitlines()
        assert (mount / "shared").read_bytes() == b"x"*1003
        cli("join", "--name", "beta", "demo", "sh", "-ec",
            """sh -ec 'printf y >> shared; true'; true""")
        with (mount / "shared").open("ab") as f:
            f.write(b"z")
        assert (mount / "shared").read_bytes().endswith(b"yz")
        assert not (base / "shared").exists()
    finally:
        p.terminate()
        assert p.wait(10) == 0
    if probe:
        lines = log.read_text().splitlines()
        writes = [line.split()[2:] for line in lines if line.startswith("PROBE WRITE")]
        cache = next(line for line in lines if line.startswith("PROBE CACHE"))
        print(mode, cache, len(writes), "writes,", sum(int(w[1]) & 1 for w in writes),
              "cached,", elapsed, "expected", [direct,thread,child,os.getpid()],
              "observed", [w[0] for w in writes[:3]+writes[-1:]])
        if cache.endswith("false"):
            assert [w[0] for w in writes[:3]] == [direct,thread,child]
            assert int(writes[-1][0]) == os.getpid()
    else:
        page = json.loads(cli("events", "demo", "--limit", "1000", "--format", "json"))
        items = page["items"]
        while page["has_more"]:
            page = json.loads(cli("events", "demo", "--limit", "1000", "--after",
                                  page["next_cursor"], "--format", "json"))
            items.extend(page["items"])
        rows = [e for e in items if e["op"] == "WRITE"]
        assert [e["name"] for e in rows[:1003]] == ["alpha"]*1003
        assert [e["name"] for e in rows[-2:]] == ["beta", None]
        assert rows[-1]["reason"] == "unregistered"
        assert all(e["agent_id"] is None for e in rows if e["reason"] == "writeback")
        print("PASS direct, thread, inherited fd, nested shell, outsider, 1000 writes", elapsed)


for mode in (["original", "on", "off"] if probe else ["default"]):
    with tempfile.TemporaryDirectory() as work:
        run(mode, work)
