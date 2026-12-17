"""Compare Fix7.1, current and optionally prior CLI binaries on temporary mounts."""
import json
import os
import statistics
import subprocess as sp
import sys
import tempfile
from pathlib import Path

writer = """
import os,time,json
data=b'x'*4096
samples=[]
with open('perf','wb',buffering=0) as f:
    start=time.perf_counter_ns()
    for _ in range(1200):
        t=time.perf_counter_ns()
        f.write(data)
        samples.append(time.perf_counter_ns()-t)
    os.fsync(f.fileno())
    elapsed=round((time.perf_counter_ns()-start)/1e6,2)
samples=samples[200:]
print(json.dumps([round(1e12/sum(samples)),round(sorted(samples)[949]/1000,2),elapsed]))
"""


def bench(exe, args):
    with tempfile.TemporaryDirectory() as w:
        base = Path(w, "base")
        base.mkdir()
        env = dict(os.environ, HOME=w, XDG_STATE_HOME=w + "/state")

        def cli(*params):
            return sp.check_output([exe, *params], cwd=w, env=env, text=True,
                                   stderr=sp.DEVNULL, timeout=60)

        def size():
            return sum(p.stat().st_size for p in Path(w, ".agentfs").glob("demo.db*"))

        cli("init", "demo", "--base", base)
        before = size()
        data = json.loads(cli("exec", *args, "demo", sys.executable, "-c", writer))
        return data + [size()-before, sum(p.stat().st_size for p in Path(w, "state").rglob("*.jsonl"))]


old, new, *prior = [Path(p).resolve() for p in sys.argv[1:]]
modes = [("fix7.1", old, []), ("disabled", new, ["--no-events"]),
         ("cached", new, ["--cached-events"]), ("events", new, [])]
if prior:
    modes += [("prior-events", prior[0], []), ("prior-cached", prior[0], ["--cached-events"])]
samples = {label: [] for label, *_ in modes}
for round_num in range(5):
    for label, exe, args in (modes if round_num % 2 == 0 else reversed(modes)):
        samples[label].append(bench(exe, args))
for label, rows in samples.items():
    print(label, "writes/s, p95_us, total_ms_including_fsync, DB_growth, JSONL_bytes",
          rows, "median", list(map(statistics.median, zip(*rows))))
