"""Fix10 single-session replay and live queries on disposable Linux overlays."""
import json
import os
from pathlib import Path
import runpy
import select
import subprocess as sp
import sys
import tempfile
import uuid

mounted = runpy.run_path(str(Path(__file__).with_name("test-checkpoint-consistency.py")))["mounted"]
exe = Path(sys.argv[1]).resolve()
legacy = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else None
db = Path(".agentfs/demo.db")
a, b, c = (str(uuid.uuid4()) for _ in range(3))


def cli(*args, fail=False):
    p = sp.run([exe, *args], capture_output=True, text=True, timeout=20)
    assert (p.returncode != 0) == fail, (args, p.stdout, p.stderr)
    return p.stderr if fail else p.stdout


def query(*args):
    return json.loads(cli("conflicts", db, "--format", "json", *args))


def replay():
    cli("exec", "demo", "true")
    meta = json.loads(cli("events", db, "--sessions", "--format", "json"))[-1]
    sid = meta["session_id"]
    directory = Path("state/agentfs/events") / meta["workspace_id"] / sid
    journal, = directory.glob("*.jsonl")
    end = directory / "end.json"
    tail = json.loads(end.read_text())

    def event(agent, sec, path="script", op="WRITE", **extra):
        row = dict(version=1, workspace_id=meta["workspace_id"], session_id=sid,
                   time=f"2026-12-18T00:00:{sec:02}Z", kind="file", result="ok",
                   op=op, agent_id=agent, name="same", attribution="direct",
                   path=path, path_status="known", written_bytes=1)
        return {**row, **extra}

    def load(*rows):
        journal.write_text("".join(json.dumps({"seq": i, **row}) + "\n"
                                   for i, row in enumerate(rows, 1)))
        last = rows[-1].get("seq", len(rows))
        end.write_text(json.dumps(dict(tail, last_seq=last, persisted=last)))
        return query("--session", sid)

    result = load(event(a, 0), event(a, 1), event(c, 2, "other"),
                  event(b, 6, op="TRUNCATE"), event(b, 7),
                  event(a, 8, attribution="descendant"), event(b, 9), event(c, 10))
    assert not result["incomplete"] and result["window_seconds"] == 5
    pair, third = result["items"]
    assert pair["reason"] == "rapid_overwrite" and pair["count"] == 3
    assert [pair[k]["seq"] for k in ("first", "trigger", "last")] == [2, 4, 7]
    assert pair["first"]["agent_id"] == a and pair["trigger"]["agent_id"] == b
    assert third["count"] == 1 and third["trigger"]["agent_id"] == c
    assert "rapid_overwrite" in cli("conflicts", "demo")
    assert load(event(a, 0), event(b, 5, time="2026-12-18T00:00:05.000000001Z"))["items"] == []
    assert len(query("--window-seconds", "6")["items"]) == 1
    assert load(event(a, 0), event(a, 1), event(b, 1, "other"), event(b, 2, written_bytes=0),
                event(b, 3, result="error"), event(b, 4, op="UNLINK"), event(b, 5),
                event(a, 6, op="CREATE"), event(a, 7))["items"] == []
    item, = load(event(a, 0), event(b, 0, "tmp"), event(b, 1, "tmp", "RENAME", new_path="script"),
                 event(a, 2, "tmp"))["items"]
    assert item["trigger"]["source_path"] == "tmp" and item["path"] == "script"
    assert load(event(a, 0), event(b, 1), event(b, 5), event(a, 7))["items"][1]["count"] == 1
    for reason, row in [
        ("writeback", event(None, 1, attribution="unknown", reason="writeback")),
        ("unknown_member", event(None, 1)),
        ("unknown_path", event(b, 1, path_status="ambiguous")),
        ("invalid_time", event(a, 1, time="bad")),
        ("invalid_record", event(b, 1, session_id=str(uuid.uuid4()))),
        ("invalid_record", event(b, 1, workspace_id="wrong")),
    ]:
        result = load(event(a, 0), row, event(b, 2))
        assert result["incomplete"] and result["unknown"] == {reason: 1} and not result["items"], result
    assert load(event(a, 2), event(b, 1))["unknown"] == {"clock_reversed": 1}
    result = load(event(a, 0), event(b, 1, seq=3))
    assert result["incomplete"] and not result["items"] and result["gaps"][0]["reason"] == "missing"
    load(event(a, 0), event(b, 1))
    journal.write_text(journal.read_text().replace("\n", "\nbad\n", 1))
    result = query()
    assert result["incomplete"] and not result["items"] and result["gaps"][0]["reason"] == "corrupt_record"
    assert "No active session" in cli("conflicts", db, "--watch", fail=True)
    for invalid in ["0", "86401"]:
        cli("conflicts", db, "--window-seconds", invalid, fail=True)
    print("PASS conflict replay, nanosecond boundary, grouping, invalid and missing evidence")
    return sid


def live(binary, previous):
    def update():
        assert select.select([watch.stdout], [], [], 8)[0], "watch timed out"
        return json.loads(watch.stdout.readline())

    watch = writer = None
    try:
        with mounted(binary, db, Path("mnt")):
            watch = sp.Popen([exe, "conflicts", db, "--watch", "--format", "json"],
                             text=True, stdout=sp.PIPE)
            start = update()
            assert start["running"] and start["session_id"] != previous and not start["items"]
            assert query("--session", previous)["incomplete"]
            writer = sp.Popen([exe, "join", "--name", "codex", "demo", "sh", "-ec",
                               "printf first >shared && echo ready && read again && printf last >>shared"],
                              stdin=sp.PIPE, stdout=sp.PIPE, text=True)
            assert select.select([writer.stdout], [], [], 8)[0]
            assert writer.stdout.readline().strip() == "ready"
            cli("join", "--name", "qwen", "demo", "sh", "-ec", "printf next >tmp && mv tmp shared")
            notice = update()
            item, = notice["items"]
            assert notice["running"] and not notice["incomplete"], notice
            assert item["path"] == "shared" and item["trigger"]["op"] == "RENAME", item
            assert item["first"]["agent_id"] != item["trigger"]["agent_id"]
            assert item["first"]["name"] == "codex" and item["trigger"]["name"] == "qwen"
            assert Path("mnt/shared").read_text() == "next"
            assert query()["items"] == [item]
            writer.communicate("again\n", timeout=8)
            assert writer.returncode == 0
            merged, = update()["items"]
            assert merged["trigger"] == item["trigger"] and merged["count"] == 2
            assert merged["last"]["agent_id"] == merged["first"]["agent_id"]
            assert Path("mnt/shared").read_text() == "nextlast"
            cli("join", "--name", "codex", "demo", "sh", "-ec", "printf reentry >>shared")
            reentry, = update()["items"]
            assert reentry["first"]["name"] == reentry["trigger"]["name"] == "codex"
            assert reentry["first"]["agent_id"] != reentry["trigger"]["agent_id"]
        assert not update()["running"]
        assert watch.wait(5) == 0
        assert query()["items"] == [merged, reentry]
        print("PASS FUSE watch, same-name re-entry, rename and replay", binary)
    finally:
        if writer and writer.poll() is None:
            writer.communicate("again\n", timeout=8)
        if watch and watch.poll() is None:
            watch.kill()
            watch.wait(5)


with tempfile.TemporaryDirectory() as work:
    os.chdir(work)
    try:
        os.environ.update(HOME=work, XDG_STATE_HOME=work + "/state")
        Path("base").mkdir()
        Path("mnt").mkdir()
        cli("init", "demo", "--base", Path("base").resolve())
        previous = replay()
        live(exe, previous)
        if legacy:
            live(legacy, previous)
    finally:
        os.chdir("/")
