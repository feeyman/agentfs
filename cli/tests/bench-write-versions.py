"""Usage: python3 bench-write-versions.py original fix85 fix86 [rounds] >results.csv"""

import csv
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

writer = """
from concurrent.futures import ThreadPoolExecutor
import json, os, sys, threading, time
n, size, total, sync = map(int,sys.argv[1:])
start = []
barrier = threading.Barrier(n, action=lambda: start.append(time.perf_counter_ns()))
def write(i):
    samples = []
    with open(str(i), 'wb', buffering=0) as f:
        blocks = [(i*total+j+1).to_bytes(4,'little') * (size//4) for j in range(total//n)]
        barrier.wait(timeout=10)
        for block in blocks:
            t=time.perf_counter_ns()
            if f.write(block) != size: raise IOError('short write')
            if sync: os.fsync(f.fileno())
            samples.append(time.perf_counter_ns()-t)
        if not sync: os.fsync(f.fileno())
        return samples, time.perf_counter_ns()
with ThreadPoolExecutor(n) as pool:
    results = list(pool.map(write, range(n)))
elapsed = (max(end for _, end in results)-start[0])/1e6
lat = sorted(t for samples, _ in results for t in samples)
print(json.dumps([round(elapsed,3), round(lat[(total*95+99)//100-1]/1000,3)]))
"""


def run(exe, original, flags, n, size, total, sync, *, batch_stats=False):
    with tempfile.TemporaryDirectory() as w:
        base = Path(w, "base")
        base.mkdir()
        env = dict(os.environ, HOME=w, XDG_STATE_HOME=w + "/state")
        for key in ("AGENTFS_WRITE_BATCH", "AGENTFS_WRITE_BATCH_STATS"):
            env.pop(key, None)

        if batch_stats:
            env.update(AGENTFS_WRITE_BATCH="1", AGENTFS_WRITE_BATCH_STATS="1")

        def cli(*args):
            p = subprocess.run(
                [exe, *args],
                cwd=w,
                env=env,
                capture_output=True,
                timeout=60,
                check=False,
            )
            if p.returncode:
                raise RuntimeError(p.stderr.decode())
            return p.stdout

        cli("init", "demo", "--base", base)
        mnt = Path(w, "mnt")
        mnt.mkdir()
        p = subprocess.Popen(
            [exe, "mount", "-f", *flags, "demo", mnt],
            cwd=w,
            env=env,
            stderr=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
        )
        try:
            db = Path(w, ".agentfs/demo.db").stat()
            record = Path(
                f"/tmp/agentfs-workspaces-{os.geteuid()}/{db.st_dev}-{db.st_ino}.json"
            )
            for _ in range(500):
                if p.poll() is not None:
                    raise RuntimeError(p.stderr.read())
                if mnt.is_mount() and (original or record.exists()):
                    break
                time.sleep(0.01)
            else:
                raise TimeoutError("mount")
            args = [
                sys.executable,
                "-c",
                writer,
                str(n),
                str(size),
                str(total),
                str(sync),
            ]
            if original:
                output = subprocess.check_output(args, cwd=mnt, env=env, timeout=60)
            else:
                output = cli("join", "--name", "bench", "demo", *args)
            elapsed, p95 = json.loads(output)
        finally:
            if p.poll() is None:
                if original and mnt.is_mount():
                    subprocess.run(["fusermount3", "-u", mnt], check=True)
                else:
                    p.terminate()
            try:
                _, err = p.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
                subprocess.run(["fusermount3", "-uz", mnt], check=False)
                raise
        if p.returncode or mnt.is_mount():
            raise RuntimeError(err)
        for i in range(n):
            data = b"".join(
                (i * total + j + 1).to_bytes(4, "little") * (size // 4)
                for j in range(total // n)
            )
            if cli("fs", "demo", "cat", "/" + str(i)) != data:
                raise RuntimeError("readback failed")
        if list(base.iterdir()):
            raise RuntimeError("modified base")
        events = [
            e
            for log in Path(w, "state").rglob("*.jsonl")
            for e in map(json.loads, log.read_text().splitlines())
            if e["op"] == "WRITE"
        ]
        if any(e["errno"] for e in events):
            raise RuntimeError("event error")
        if not original and not flags:
            expected = {
                (str(i), j * size, "bench", size)
                for i in range(n)
                for j in range(total // n)
            }
            actual = {
                (e["path"], e["offset"], e["name"], e["written_bytes"]) for e in events
            }
            if len(events) != total or actual != expected:
                raise RuntimeError("missing, duplicate or misattributed write")
        if any(e.get("reason") == "writeback" and e.get("agent_id") for e in events):
            raise RuntimeError("misattributed writeback")
        if "--no-events" in flags and events:
            raise RuntimeError("events recorded while disabled")
        if batch_stats:
            counts = re.search(rb"batch counts (\[.*\])", err)
            if not counts:
                raise RuntimeError("missing batch statistics")
            hist = json.loads(counts[1])
            if sum(i * v for i, v in enumerate(hist)) != total:
                raise RuntimeError(f"incomplete batch statistics {hist}")
            return elapsed, p95, sum(hist)
        return elapsed, p95, len(events), sum(not e.get("name") for e in events)


def main():
    if len(sys.argv) not in (4, 5):
        sys.exit(__doc__)
    rounds = int(sys.argv[4]) if len(sys.argv) == 5 else 7
    if rounds < 1:
        sys.exit("rounds must be positive")
    old, prior, new = (Path(p).resolve() for p in sys.argv[1:4])
    for binary in (old, prior, new):
        print(
            subprocess.check_output([binary, "--version"], text=True).strip(),
            file=sys.stderr,
        )
    modes = [("v0.6.4", old, [])]
    for mode, flags in [
        ("precise", []),
        ("cached", ["--cached-events"]),
        ("off", ["--no-events"]),
    ]:
        modes.extend([("fix8.5/" + mode, prior, flags), ("fix8.6/" + mode, new, flags)])
    cases = [(n, 4096, 1200, 0) for n in (1, 4, 8)] + [
        (1, 131072, 40, 0),
        (1, 4096, 100, 1),
    ]
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(
        [
            "round",
            "threads",
            "block_bytes",
            "writes",
            "fsync_each",
            "mode",
            "total_ms",
            "p95_us",
            "write_events",
            "unnamed_events",
        ]
    )
    for r in range(rounds):
        for k, case in enumerate(cases):
            # Rotate each configuration through all positions every seven rounds.
            for j in range(len(modes)):
                mode, exe, flags = modes[(j + r + k) % len(modes)]
                row = run(exe, mode == "v0.6.4", flags, *case)
                out.writerow([r + 1, *case, mode, *row])
                sys.stdout.flush()


if __name__ == "__main__":
    main()
