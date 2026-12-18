"""End-to-end Linux FUSE restore drills and write-path comparisons. CSV on stdout."""
import argparse
import csv
import json
import os
import runpy
import select
import shutil
import subprocess as sp
import sys
import tempfile
import time
from contextlib import contextmanager, nullcontext
from pathlib import Path

here = Path(__file__).resolve().parent
fixture = runpy.run_path(str(here / "test-checkpoint-consistency.py"))
writes = runpy.run_path(str(here / "bench-write-batch.py"))
manifest = fixture["manifest"]
digest = fixture["digest"]
mounted = fixture["mounted"]


@contextmanager
def project(exe):
    original = Path.cwd()
    saved = os.environ.copy()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        try:
            os.chdir(root)
            for key in list(os.environ):
                if key.startswith("AGENTFS_"):
                    del os.environ[key]
            os.environ.update(HOME=str(root), TMPDIR=str(root / "scratch"),
                              XDG_STATE_HOME=str(root / "state"))
            for name in ("base", "mnt", "scratch", "out"):
                (root / name).mkdir()
            sp.run([exe, "init", "demo", "--base", root / "base"],
                   check=True, timeout=30, stdout=sp.DEVNULL)
            yield root, root / ".agentfs/demo.db", root / "mnt"
        finally:
            os.chdir(original)
            os.environ.clear()
            os.environ.update(saved)


def allocated(*roots):
    total = 0
    for root in roots:
        for parent, _, files in os.walk(root):
            for name in files:
                try:
                    total += (Path(parent) / name).stat().st_blocks * 512
                except FileNotFoundError:
                    pass  # staging directory renamed between list and stat
    return total


def hwm(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return int(line.split()[1])
    return 0


def measure(exe, row, op, paths, *args):
    start = time.perf_counter()
    peak = rss = 0
    with sp.Popen([exe, "checkpoint", op, *args], stdout=sp.DEVNULL) as p:
        try:
            while p.poll() is None:
                if time.perf_counter() - start > 300:
                    raise TimeoutError(op)
                try:
                    rss = max(rss, hwm(p.pid))
                except (FileNotFoundError, ProcessLookupError):
                    pass
                peak = max(peak, allocated(*paths))
                time.sleep(.001)
        finally:
            if p.poll() is None:
                p.kill()
        if p.returncode:
            raise sp.CalledProcessError(p.returncode, p.args)
    row[op + "_ms"] = round(1000 * (time.perf_counter() - start), 3)
    row[op + "_peak_bytes"] = max(peak, allocated(*paths))
    row[op + "_rss_kib"] = rss


def add_data(path, case, base):
    if case == "small-files":
        tree = path / ("config" if base else "logs")
        tree.mkdir()
        for i in range(2000 if base else 500):
            (tree / f"{i:04d}").write_bytes(i.to_bytes(4, "little") * 64)
    if case in ("large-file", "large-read"):
        block = bytes(range(256)) * 4096
        with (path / ("model.bin" if base else "result.bin")).open("wb") as f:
            for _ in range(128 if base else 16):
                f.write(block)


def drill(exe, case, rollback):
    with project(exe) as (root, db, mount):
        base = root / "base"
        for name in ("ceph.conf", "stale.conf", "unchanged"):
            (base / name).write_text("original\n")
        add_data(base, case, True)
        before = manifest(base)
        # Opening BASE files through OverlayFS copies them into the delta.
        # Build the oracle independently so that inspection does not change the DB.
        reference = shutil.copytree(base, root / "reference")
        fixture["populate"](reference)
        add_data(reference, case, False)
        expected = manifest(reference)
        (root / "expected.json").write_text(json.dumps(expected, sort_keys=True))
        with mounted(exe, db, mount):
            fixture["populate"](mount)
            add_data(mount, case, False)
            if case == "large-read":
                assert digest(mount / "model.bin") == before["model.bin"][1]
            stop = time.perf_counter()
        row = dict(entries=len(expected))
        store = root / "state/agentfs/checkpoints"
        scratch = root / "scratch"
        row["source_bytes"] = allocated(db.parent)
        measure(exe, row, "create", [scratch, store], db, "--name", "ceph")
        with mounted(exe, db, mount):
            row["stop_ms"] = round(1000 * (time.perf_counter() - stop), 3)
            (mount / "ceph.conf").unlink()
            (mount / "ceph_health_check.sh").write_text("exit 1\n")
            (mount / "mistake").touch()
            assert not (mount / "ceph.conf").exists() and (mount / "mistake").exists()
        row["base_bytes"] = allocated(base)
        source = manifest(db.parent)
        row["checkpoint_bytes"] = allocated(store)
        measure(exe, row, "verify", [scratch], db, "ceph")
        output = root / "out/recovered.db"
        measure(exe, row, "restore", [output.parent], db, "ceph", "--output", output)
        row["restored_bytes"] = allocated(output.parent)
        row["final_growth_bytes"] = row["checkpoint_bytes"] + row["restored_bytes"]
        assert not list(scratch.iterdir())
        with mounted(rollback or exe, output, mount):
            fixture["check_view"](mount, json.loads((root / "expected.json").read_text()))
        sp.run([exe, "exec", output, "bash", "tests/run_tests.sh"], check=True, timeout=30)
        assert source == manifest(db.parent)
        with mounted(exe, db, mount):
            assert not (mount / "ceph.conf").exists() and (mount / "mistake").exists()
            assert (mount / "ceph_health_check.sh").read_text() == "exit 1\n"
        assert before == manifest(base)
        return row


@contextmanager
def slow_reader(exe, mount):
    # Pre-fill the pipe before timing writes so the observer is already blocked.
    (mount / "warm").write_bytes(b"warm")
    for i in range(32):
        (mount / f"warm-{i}").touch()
    with sp.Popen([exe, "events", "demo", "--watch", "--format", "json"],
                  stdout=sp.PIPE, pipesize=4096) as p:
        try:
            for _ in range(500):
                if p.poll() is not None:
                    raise RuntimeError("watch exited")
                if select.select([p.stdout], [], [], .01)[0]:
                    break
            else:
                raise TimeoutError("no watch output")
            yield
            assert p.poll() is None
        finally:
            p.terminate()
            p.communicate(timeout=10)


def compare(exe, case):
    with project(exe) as (root, db, mount):
        def cli(*args):
            return sp.check_output([exe, *args], timeout=60)
        before = allocated(db.parent)
        members = case == "3members"
        n = 3 if members else 1 if case == "slow" else int(case)
        with mounted(exe, db, mount):
            with slow_reader(exe, mount) if case == "slow" else nullcontext():
                if members:
                    elapsed, p95 = writes["members_run"](cli, root, n)
                else:
                    elapsed, p95 = json.loads(cli("join", "--name", "bench", "demo",
                        sys.executable, "-c", writes["WRITER"], str(n), "normal"))
                record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}") / (fixture["key"](db) + ".json")
                rss = hwm(json.loads(record.read_text())["pid"])
        growth = allocated(db.parent) - before
        for i in range(n):
            expected = b"".join((i * 1200 + j).to_bytes(4, "little") * 1024
                                for j in range(1200 // n))
            assert cli("fs", db, "cat", f"/{i}") == expected
        assert not list((root / "base").iterdir())
        events = [json.loads(line) for path in (root / "state").rglob("*.jsonl")
                  for line in path.read_text().splitlines()]
        seen = set()
        for event in events:
            if event["op"] == "WRITE" and event["path"] != "warm":
                assert event["errno"] == 0 and event["written_bytes"] == 4096
                assert event["name"] == ("bench-" + event["path"] if members else "bench")
                seen.add((event["path"], event["offset"]))
        assert seen == {(str(i), j * 4096) for i in range(n) for j in range(1200 // n)}
        return dict(ms=round(elapsed, 3), p95_us=round(p95, 3),
                    writes_s=round(1200000 / elapsed), mount_rss_kib=rss,
                    db_growth_bytes=growth, event_bytes=allocated(root / "state"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--rollback", type=Path, help="also read recovered DBs through this older binary")
    mode.add_argument("--compare", nargs="+", type=Path, help="run writes with candidate and these baselines")
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error("enable assertions and use positive rounds")
    rollback = args.rollback.resolve() if args.rollback else None
    builds = [p.resolve() for p in [args.candidate, *(args.compare or [])]]
    versions = {p: sp.check_output([p, "--version"], text=True).strip().split()[-1] for p in builds}
    for p in builds + ([rollback] if rollback else []):
        print(digest(p), p, file=sys.stderr)
    cases = ("1", "4", "8", "3members", "slow") if args.compare else ("ceph", "small-files", "large-file", "large-read")
    writer = None
    for r in range(args.rounds):
        for i, case in enumerate(cases):
            offset = (i + r) % len(builds)
            for exe in builds[offset:] + builds[:offset]:
                row = dict(round=r + 1, case=case, version=versions[exe])
                row.update(compare(exe, case) if args.compare else drill(exe, case, rollback))
                if writer is None:
                    writer = csv.DictWriter(sys.stdout, row.keys(), lineterminator="\n")
                    writer.writeheader()
                writer.writerow(row)
                sys.stdout.flush()


if __name__ == "__main__":
    main()
