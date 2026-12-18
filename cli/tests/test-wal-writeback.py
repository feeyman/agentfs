"""Check writeback cadence, file locks, event modes and recovery on Linux FUSE."""

import fcntl
import json
import os
import re
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time


def check_lock(path):
    with path.open("rb") as f:
        try:
            fcntl.lockf(f, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        raise AssertionError(f"missing exclusive lock on {path}")


def run(exe, mode, enabled):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        mount = root / "mnt"
        mount.mkdir()
        (root / "base").mkdir()
        env = dict(os.environ, HOME=tmp, XDG_STATE_HOME=tmp + "/state",
                   AGENTFS_WRITE_BATCH_STATS="1", AGENTFS_WAL_WRITEBACK=str(int(enabled)))

        def cli(*args):
            return sp.check_output([exe, *args], cwd=root, env=env, timeout=30)

        cli("init", "demo", "--base", root / "base")
        db = root / ".agentfs/demo.db"
        wal = Path(str(db) + "-wal")
        st = db.stat()
        record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}/{st.st_dev}-{st.st_ino}.json")
        opts = [mode] if mode else []
        p = sp.Popen([exe, "mount", "-f", *opts, "demo", "mnt"], cwd=root,
                     env=env, stderr=sp.PIPE, text=True)
        try:
            for _ in range(500):
                if mount.is_mount() and record.exists():
                    break
                if p.poll() is not None:
                    raise RuntimeError(p.stderr.read())
                time.sleep(.01)
            else:
                raise TimeoutError("mount")
            check_lock(db)
            check_lock(wal)
            cli("join", "--name", "client", "demo", sys.executable, "-c", """
import os
with open("data", "wb", buffering=0) as f:
    for i in range(241):
        assert f.write(bytes([i])*4096) == 4096
    os.fsync(f.fileno())
""")
            check_lock(db)
            check_lock(wal)
        finally:
            p.terminate()
            try:
                _, err = p.communicate(timeout=10)
            except sp.TimeoutExpired:
                p.kill()
                p.wait()
                sp.run(["fusermount3", "-uz", mount], check=False)
                raise
        assert p.returncode == 0 and not mount.is_mount(), err
        if enabled and not mode:
            match = re.search(r"wal hints (\d+) disabled (true|false) merged (\d+)", err)
            assert match, err
            if match[2] == "false":
                assert int(match[1]) > 0 and int(match[1]) + int(match[3]) == 12, err
            else:
                assert int(match[1]) + int(match[3]) <= 12, err
        else:
            assert "wal hints" not in err, err
        assert cli("fs", "demo", "cat", "/data") == b"".join(bytes([i])*4096 for i in range(241))
        events = [e for log in (root / "state").rglob("*.jsonl")
                  for e in map(json.loads, log.read_text().splitlines()) if e["op"] == "WRITE"]
        if not mode:
            assert len(events) == 241
            for i, e in enumerate(events):
                assert (e["name"], e["offset"], e["written_bytes"], e["errno"]) == (
                    "client", i * 4096, 4096, 0), e
        elif mode == "--no-events":
            assert not events
        else:
            assert events and all(not e.get("agent_id") for e in events if e.get("reason") == "writeback")
        print("PASS", mode or "precise", enabled, [s for s in err.splitlines() if s.startswith("wal hints")])


if __name__ == "__main__":
    if not __debug__:
        sys.exit("enable assertions")
    for mode, enabled in [("", True), ("", False), ("--cached-events", True), ("--no-events", True)]:
        run(Path(sys.argv[1]).resolve(), mode, enabled)
