#!/usr/bin/env python3
"""Linux integration test. Run with python3 tests/test-workspace.py BIN."""
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import struct
import subprocess as sp
import sys
import tempfile
import time

exe = Path(sys.argv[1]).resolve()
children = []


def run(*args, code=0):
    p = sp.run([exe, *args], capture_output=True, text=True, timeout=15)
    assert p.returncode == code, (args, p.returncode, p.stdout, p.stderr)
    return p.stdout if not code else p.stderr


def spawn(*args):
    p = sp.Popen([exe, *args], stderr=sp.PIPE, text=True)
    children.append(p)
    return p


def wait_for(test):
    for _ in range(200):
        if test():
            return
        time.sleep(.025)
    raise AssertionError(f"timed out, children {[p.poll() for p in children]}")


def members():
    return json.loads(run("agents", db, "--format", "json"))


def info():
    return json.loads(record.read_text())


def clean():
    assert not record.exists() and not sock.exists()
    assert "No active mount" in run("agents", db, code=1)


def request(s, **changes):
    session = info()
    request = {k: session[k] for k in ("version", "session_id", "identity")}
    payload = json.dumps(dict(request, **changes)).encode()
    s.settimeout(5)
    s.connect(str(sock))
    s.sendall(struct.pack(">I", len(payload)) + payload)
    size, = struct.unpack(">I", s.recv(4, socket.MSG_WAITALL))
    return json.loads(s.recv(size, socket.MSG_WAITALL))


def protocol_error(**changes):
    with socket.socket(socket.AF_UNIX) as s:
        return request(s, **changes)["Error"]


def manual():
    clean()
    p = spawn("mount", "--foreground", db, "mnt")
    wait_for(record.exists)
    original = info()
    assert original["pid"] == p.pid and not original["managed"]
    assert sock.stat().st_mode & 0o777 == 0o600
    assert "version" in protocol_error(version=42)
    assert "Stale" in protocol_error(session_id="expired")
    assert "mismatch" in protocol_error(identity={"dev": 0, "ino": 0})
    error = run("exec", db, "qwen", "--prompt", "private", code=1)
    assert error.splitlines() == [f"Error: DB already mounted or starting: {db}",
                                  'tips: agentfs join "$DB" qwen'], error
    unusual = "agent's name; echo"
    tip = run("exec", "demo", unusual, code=1).splitlines()[-1]
    assert shlex.split(tip) == ["tips:", "agentfs", "join", "$DB", unusual]
    assert "Failed to execute" in run("join", db, "no-such-test-command", code=1)
    run("join", db, "sh", "-c", "exit 37", code=37)
    for _ in range(100):
        run("join", "alias.db", "true")
    assert members() == [] and info() == original
    # A direct visitor is unregistered. File replacement must not attach to the old DB.
    Path("mnt/unregistered").touch()
    assert members() == []
    db.rename("saved.db")
    db.touch()
    try:
        assert "No active mount" in run("join", db, "true", code=1)
        assert "mismatch" in run("agents", "saved.db", code=1)
    finally:
        Path("saved.db").replace(db)
    p.terminate()
    assert p.wait(5) == 0
    assert not os.path.ismount("mnt")
    clean()
    # A stale record with a reused, live PID and a wrong start time.
    original.update(pid=os.getpid(), start_ticks=0)
    record.write_text(json.dumps(original))
    assert "Stale" in run("agents", db, code=1)
    run("exec", db, "true")
    clean()
    run("mount", "demo", "mnt")
    assert run("join", db, "cat", "file") == "original"
    sp.run(["fusermount3", "-u", "mnt"], check=True)
    wait_for(lambda: not record.exists())
    clean()
    print("PASS manual mount, protocol, aliases, replacement, PID reuse, 100 joins")


def managed():
    assert "Failed to execute" in run("exec", db, "no-such-test-command", code=1)
    clean()
    first = spawn("exec", db, "sh", "-ec",
                  'echo shared > file; touch "$work/ready"; until test -f "$work/end"; do sleep .05; done')
    wait_for(Path("ready").exists)
    session = info()
    mount = Path(session["mountpoint"])
    assert session["managed"] and mount.is_mount()
    assert 'tips: agentfs join "$DB" claude' in run("exec", "alias.db", "claude", code=1).splitlines()
    readers = [spawn("join", "--name", name, alias, "sh", "-ec",
                     'test "$(cat file)" = shared; touch "$work/$1"; exec sleep 30', "_", name)
               for name, alias in [("a", "alias.db"), ("b", ".agentfs/demo.db")]]
    wait_for(lambda: Path("a").exists() and Path("b").exists())
    wait_for(lambda: len(members()) == 3)
    rows = members()
    assert {m["name"] for m in rows} == {"a", "b", "sh"}
    assert len({m["agent_id"] for m in rows}) == 3
    assert {m["launcher_pid"] for m in rows} == {first.pid, *(p.pid for p in readers)}
    for m in rows:
        assert Path(f'/proc/{m["pid"]}/cwd').resolve() == mount
        assert m["agent_id"] in run("agents", db)
    assert "already in use" in run("join", db, "sh", code=1)
    assert info() == session
    Path("end").touch()
    assert first.wait(5) == 0 and len(members()) == 2
    assert run("join", "demo", "cat", "file") == "shared\n"
    readers[0].kill()
    readers[0].wait(5)
    wait_for(lambda: len(members()) == 1)
    readers[1].terminate()
    assert readers[1].wait(5) == 143
    wait_for(lambda: not mount.exists())
    clean()
    assert Path("base/file").read_text() == "original"
    assert not Path("base/unregistered").exists()
    run("diff", db)
    run("timeline", db)
    print("PASS three agents, direct PIDs, shared data, unchanged BASE, disconnect, rollback")


def race():
    starters = [spawn("exec", alias, "sleep", "30") for alias in ("demo", "alias.db")]
    wait_for(lambda: record.exists() and any(p.poll() is not None for p in starters))
    winner, = [p for p in starters if p.poll() is None]
    loser, = [p for p in starters if p is not winner]
    assert 'tips: agentfs join "$DB" sleep' in loser.stderr.read().splitlines()
    wait_for(lambda: len(members()) == 1)
    session = info()
    os.kill(session["pid"], signal.SIGKILL)
    assert winner.wait(5) != 0
    run("exec", db, "true")
    clean()
    assert not Path(session["mountpoint"]).exists()
    print("PASS atomic first exec and recovery after service SIGKILL")


def last_exit():
    # Hold a reservation between Ready and the PID message while the last
    # running member leaves. Closing this pending socket must then unmount.
    first = spawn("exec", db, "sleep", "30")
    wait_for(record.exists)
    with socket.socket(socket.AF_UNIX) as s:
        mount = Path(request(s, name="pending")["Ready"]["mountpoint"])
        first.terminate()
        assert first.wait(5) == 143 and mount.is_mount()
        assert run("join", db, "cat", "file") == "shared\n"
    wait_for(lambda: not mount.exists())
    clean()
    print("PASS last exit during pending join")


def sandbox():
    name = "fix7-" + str(os.getpid())
    p = spawn("run", "--session", name, "sh", "-ec", "echo isolated > sandbox-file; echo ready; sleep 3")
    wait_for(lambda: (Path(".agentfs/run") / name / "delta.db").exists())
    time.sleep(.3)
    assert "isolated" in run("run", "--session", name, "cat", "sandbox-file")
    assert "No active mount" in run("agents", Path(".agentfs/run") / name / "delta.db", code=1)
    assert p.wait(8) == 0 and not Path("sandbox-file").exists()
    print("PASS run --session isolation and sharing")


with tempfile.TemporaryDirectory() as work:
    os.chdir(work)
    os.environ.update(work=work, HOME=work)
    Path("mnt").mkdir()
    Path("base").mkdir()
    Path("base/file").write_text("original")
    run("init", "demo", "--base", str(Path("base").resolve()))
    db = Path(".agentfs/demo.db").resolve()
    Path("alias.db").symlink_to(db)
    st = db.stat()
    runtime = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}")
    record = runtime / f"{st.st_dev}-{st.st_ino}.json"
    sock = record.with_suffix(".sock")
    try:
        manual()
        managed()
        race()
        last_exit()
        sandbox()
    finally:
        Path("end").touch()
        for child in children:
            if child.poll() is None:
                child.terminate()
            child.wait(10)
            if sys.exc_info()[0] and child.returncode:
                print(child.stderr.read(), file=sys.stderr)
        if os.path.ismount("mnt"):
            sp.run(["fusermount3", "-uz", "mnt"], check=True)
        os.chdir("/")
