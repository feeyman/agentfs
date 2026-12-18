"""Balanced three-member local FUSE trials. Usage: python3 bench-write-policy.py BIN [rounds]"""
import csv
import json
from pathlib import Path
import runpy
import sys
import time

helpers = runpy.run_path(str(Path(__file__).with_name("test-write-policy.py")))
workspace, team, publish, cli, db = (helpers[k] for k in ("workspace", "team", "publish", "cli", "db"))
modes = ["off", "warn", "enforce"]


def trial(mode):
    with workspace():
        with team(mode) as (dev, qa, reader):
            if mode == "enforce":
                publish(codex=["src"], qwen=["tests"])
            dev.run("""os.mkdir('src')
Path('src/ceph_health_check.sh').write_text("echo HEALTH_OK\\n")
f=open('src/ceph_health_check.sh','ab')""")
            qa.run("""os.mkdir('tests')
Path('tests/run.sh').write_text('test "$(sh src/ceph_health_check.sh)" = HEALTH_OK\\n')
subprocess.run(['sh','tests/run.sh'],check=True)""")
            assert reader.run("result=Path('src/ceph_health_check.sh').read_text()") == "echo HEALTH_OK\n"
            reader.run("open('src/ceph_health_check.sh','ab').close()", denied=mode == "enforce")
            if mode == "enforce":
                publish(qwen=["src", "tests"])
            # Handoff leaves one existing writable handle. Test a new writer,
            # replacement of the old object and rapid replacement of the path.
            qa.run("""g=open('src/ceph_health_check.sh','ab')
g.close()
Path('tests/new').write_text("echo HEALTH_OK\\n")
os.replace('tests/new','src/ceph_health_check.sh')""")
            dev.run("f.close()")
            reader.run("subprocess.run(['sh','tests/run.sh'],check=True)")
            if mode == "enforce":
                publish(codex=["src"], qwen=["tests"])
            for a, directory in [(dev, "src"), (qa, "tests")]:
                a.run(f"fd=os.open('{directory}/log',os.O_WRONLY|os.O_CREAT,0o600); block=b'x'*4096")
            begin = time.perf_counter_ns()
            for a in (dev, qa):
                a.start("result=sum(os.pwrite(fd,block,i*4096) for i in range(512)); os.close(fd)")
            reader.start("result=sum(len(Path('src/ceph_health_check.sh').read_bytes()) for _ in range(32))")
            assert dev.finish() == qa.finish() == 512 * 4096 and reader.finish() == 32 * 15
            elapsed = (time.perf_counter_ns() - begin) / 1e6
            for directory in ("src", "tests"):
                assert Path(f"mnt/{directory}/log").read_bytes() == b"x" * (512 * 4096)
        alerts = json.loads(cli("conflicts", db, "--format", "json"))
        assert not alerts["incomplete"], alerts["unknown"]
        expected = [("rapid_overwrite", "qwen"), ("overlapping_writers", "qwen"),
                    ("replace_while_open", "qwen")]
        if mode != "enforce":
            expected.append(("overlapping_writers", "claude"))
        found = [(item["reason"], item["trigger"]["name"]) for item in alerts["items"]]
        assert all(i["path"] == "src/ceph_health_check.sh" for i in alerts["items"])
        for pair in found:
            assert pair in expected, found
            expected.remove(pair)
        assert len(expected) == (3 if mode == "off" else 0), expected
        return f"{elapsed:.3f}", len(found), 0, len(expected), int(mode == "enforce")


out = csv.writer(sys.stdout, lineterminator="\n")
out.writerow(["round", "mode", "elapsed_ms", "detected", "false_positive", "missed", "denied"])
for i in range(int(sys.argv[2]) if len(sys.argv) > 2 else 9):
    for mode in modes[i % 3:] + modes[:i % 3]:
        out.writerow([i+1, mode, *trial(mode)])
        sys.stdout.flush()
