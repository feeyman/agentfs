"""Integration tests for event history on a real Linux FUSE overlay."""
from contextlib import closing
import json
import os
from pathlib import Path
import subprocess as sp
import shutil
import sqlite3
import sys
import tempfile
import time

exe = Path(sys.argv[1]).resolve()
old = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else None


def cli(*args, binary=exe, fail=False):
    p = sp.run([binary, *args], capture_output=True, text=True, timeout=30)
    assert (p.returncode != 0) == fail, (args, p.stdout, p.stderr)
    return p.stderr if fail else p.stdout


def events(*args):
    return json.loads(cli("events", "demo", "--format", "json", *args))


def join(name, code):
    cli("join", "--name", name, "demo", sys.executable, "-c", code)


def mount(*args, binary=exe):
    p = sp.Popen([binary, "mount", "--foreground", *args, "demo", "mnt"])
    for _ in range(200):
        if record.exists():
            return p
        assert p.poll() is None
        time.sleep(.025)
    p.terminate()
    p.wait(5)
    raise AssertionError("mount timeout")


def stop(p):
    p.terminate()
    assert p.wait(8) == 0


def by_agent():
    args = ["diff", "--live", "--stat", "--by-agent"]
    assert "--by-agent" in cli("diff", "--help")
    assert "--stat" in cli("diff", "--live", "--by-agent", "demo", fail=True)
    assert "--live" in cli("diff", "--stat", "--by-agent", "demo", fail=True)
    p = mount()
    observer = None
    try:
        join("codex", "open('shared.txt','w').write('first\\n')")
        join("qwen", "import os; open('tmp','w').write('next\\n'); os.replace('tmp','shared.txt')")
        join("codex", "open('own.txt','w').write('file\\n')")
        Path("mnt/outside.txt").write_text("external\n")
        report = cli(*args, "demo", "--file", "shared.txt", "--file", "own.txt", "--file", "outside.txt")
        print(report)
        assert report.splitlines()[0].split() == ["STATUS", "AGENT", "FILE", "SIZE", "ADDED", "DELETED"]
        assert [line.split()[1:3] for line in report.splitlines()[2:5]] == [
            ["codex", "own.txt"], ["codex+qwen", "shared.txt"], ["unknown", "outside.txt"]]
        assert "3 files changed, 3 insertions(+)" in report
        output = Path("by-agent.txt")
        with output.open("w") as stream:
            observer = sp.Popen([exe, "diff", "--live", "--watch", "--stat", "--by-agent",
                                 Path(".agentfs/demo.db").resolve()], stdout=stream)
            for fragment in ("codex+qwen", "claude+codex+qwen"):
                for _ in range(250):
                    if fragment in output.read_text():
                        break
                    assert observer.poll() is None
                    time.sleep(.025)
                else:
                    raise AssertionError(output.read_text())
                if fragment == "codex+qwen":
                    join("claude", "open('shared.txt','a').write('last\\n')")
    finally:
        stop(p)
        if observer:
            assert observer.wait(8) == 0
    p = mount()
    try:
        report = cli(*args, "--file", "shared.txt", "demo")
        assert "unknown" in report and "codex" not in report
    finally:
        stop(p)
    print("PASS by-agent shared paths, rename, unknown, watch refresh, session isolation")


def watch_table():
    p = mount()
    output = Path("watch.txt")
    def wait_for(fragment):
        for _ in range(250):
            text = output.read_text()
            if fragment in text:
                return text
            assert observer.poll() is None, text
            time.sleep(.02)
        raise AssertionError((fragment, text))

    with output.open("w") as stream:
        try:
            observer = sp.Popen([exe, "events", "--watch", "demo"], stdout=stream)
            initial = wait_for("Session ")
            assert initial.startswith("Workspace ")
            join("codex", "open('watch-short','wb').write(b'first')")
            wait_for("WRITE")
            long_path = "x"*180
            join("qwen", f"import os; os.rename('watch-short', {long_path!r})")
            wait_for("RENAME")
            join("codex", "open('watch-last','wb').write(b'last')")
            wait_for("watch-last")
        finally:
            stop(p)
        assert observer.wait(timeout=8) == 0
    lines = output.read_text().splitlines()
    assert lines[-1].startswith("Session ended."), lines
    table = [line for line in lines if " | " in line]
    assert [c.strip() for c in table[0].split(" | ")] == [
        "TIME", "SEQ", "AGENT", "OP", "PATH", "BYTES", "RESULT"]
    assert sum(line.startswith("TIME") for line in lines) == 1
    def positions(line):
        return [i for i, c in enumerate(line) if c == "|"]
    assert all(positions(line) == positions(table[0]) for line in table), table
    rows = [[c.strip() for c in line.split(" | ")] for line in table[1:]]
    assert [int(row[1]) for row in rows if row[1]] == [e["seq"] for e in events()["items"]]
    assert "watch-short -> " + long_path in "".join(row[4] for row in rows)
    print("PASS watch table, one header, multiple polls, wrapped rename and stable columns")


def history():
    p = mount()
    try:
        observer = sp.Popen([exe, "events", "demo", "--watch", "--format", "json"],
                            stdout=sp.PIPE, text=True)
        assert json.loads(observer.stdout.readline())["status"] == "active"
        join("codex", "open('script','ab').write(b'private-text')")
        join("qwen", "import os; os.truncate('script',4)")
        assert Path("mnt/script").read_bytes() == Path("base/script").read_bytes() == b"base"
        join("claude", """
import os
os.mkdir('pkg')
with open('pkg/tmp','wb') as f:
    f.write(b'private-text')
    os.rename('pkg','dir')
    os.replace('dir/tmp','script')
    f.write(b'!')
os.symlink('script','link')
os.link('script','hard')
os.unlink('hard')
os.unlink('link')
os.rmdir('dir')
""")
        Path("mnt/unknown").write_bytes(b"visitor")
        join("codex", "open('a','w').write('A')")
        rows = events()["items"]
        names = {r["name"] for r in rows}
        assert names == {"codex", "qwen", "claude", None}, rows
        assert {r["op"] for r in rows} >= {"CREATE", "WRITE", "TRUNCATE", "RENAME",
                                          "LINK", "SYMLINK", "UNLINK", "MKDIR", "RMDIR"}
        writes = [r for r in rows if r["op"] == "WRITE"]
        assert [r["name"] for r in writes] == ["codex", "claude", None, "codex"], rows
        assert writes[1]["path"] == "script", writes[1]
        assert len({r["agent_id"] for r in events("--agent", "codex")["items"]}) == 2
        renames = events("--path", "dir/tmp")["items"]
        assert len(renames) == 1 and renames[0]["new_path"] == "script"
        assert renames[0] in events("--path", "script")["items"]
        assert renames[0]["object_id"] == writes[1]["object_id"]
        assert renames[0]["replaced_object_id"] == writes[0]["object_id"]
        assert events("--agent", "unknown")["items"] == [r for r in rows if r["name"] is None]
        assert events("--agent-id", writes[0]["agent_id"], "--since", "1h")["items"] == [writes[0]]
        assert not events("--until", rows[0]["time"])["items"]
        assert "private-text" not in json.dumps(rows)
        summary = events("--stat")
        def check_table(output, labels, expected):
            import unicodedata

            def delimiters(line):
                return [
                    sum(2 if unicodedata.east_asian_width(c) in ("W", "F") else 1
                        for c in line[:i])
                    for i, c in enumerate(line) if c == "|"
                ]

            table = [line for line in output.splitlines() if " | " in line]
            header = next(i for i, line in enumerate(table)
                          if [cell.strip() for cell in line.split(" | ")] == labels)
            aligned = table[header + 1:header + 1 + len(expected)]
            assert len(aligned) == len(expected)
            assert all(delimiters(line) == delimiters(table[header]) for line in aligned)
            assert [[cell.strip() for cell in line.split(" | ")] for line in aligned] == expected

        check_table(cli("events", "demo", "--stat"),
                    ["AGENT", "SUCCESS", "FAILED", "PATHS", "WRITTEN_BYTES", "AGENT_ID"],
                    [[str(r[k]) for k in ("name", "success", "failed", "paths",
                                          "written_bytes", "agent_id")] for r in summary["items"]])
        check_table(cli("events", "demo"),
                    ["TIME", "SEQ", "AGENT", "OP", "PATH", "BYTES", "RESULT"],
                    [[str(r["time"]), str(r["seq"]), r["name"] or "unknown", r["op"],
                      (r["path"] or "?") + (" -> " + r["new_path"] if r.get("new_path") else ""),
                      str(r.get("written_bytes", "-")),
                      "OK" if r["result"] == "ok" else f'errno {r["errno"]}']
                     for r in rows])
        coverage = summary["write_attribution"]
        assert coverage["event_mode"] == "precise"
        assert coverage["other_unknown"] == {"requests": 1, "bytes": 7}
        assert coverage["attributed"]["requests"] == 3
        assert coverage["attributed"]["bytes"] == sum(r["written_bytes"] for r in writes if r["name"])
        assert events("--stat", "--path", "missing")["write_attribution"]["attributed_bytes_percent"] is None
        stats = summary["items"]
        assert sum(r["success"] for r in stats) == len(rows)
        assert sum(r["written_bytes"] for r in stats) == sum(r["written_bytes"] for r in writes)
        first = events("--limit", "3")
        part = first
        combined = list(part["items"])
        join("late", "open('last','w').close()")
        while part["has_more"]:
            part = events("--limit", "3", "--after", part["next_cursor"])
            combined.extend(part["items"])
        assert combined == rows
        assert "Cursor" in cli("events", "demo", "--after", first["next_cursor"],
                               "--agent", "codex", fail=True)
        if old:
            cli("join", "demo", "true", binary=old)
            cli("agents", "demo", binary=old)
    finally:
        stop(p)
    observed = [json.loads(s) for s in observer.communicate(timeout=8)[0].splitlines()]
    assert observer.returncode == 0 and observed[-1]["status"] == "ended", observed[-1]
    after = events()
    assert after["status"] == "ended" and not after["gaps"]
    assert [r for r in observed if r["kind"] == "file"] == after["items"]
    assert after == json.loads(cli("events", "--workspace-id", after["workspace_id"], "--format", "json"))
    sid = after["session_id"]
    cli("exec", "demo", "sh", "-c", "echo second > other")
    assert events()["session_id"] != sid and len(events("--sessions")) == 2
    assert events("--session", sid) == after
    folder = Path("state/agentfs/events", after["workspace_id"], sid)
    segment, = folder.glob("*.jsonl")
    assert segment.stat().st_mode & 0o777 == 0o600
    assert b"private-text" not in segment.read_bytes()
    with segment.open("ab") as f:
        f.write(b'{"seq":')
    assert events("--session", sid)["status"] == "incomplete"
    print("PASS live, offline, watch, rename, history, filters, cursor, stats, corrupt tail")


def ceph_simulation():
    # All input is synthetic. The three commands share a mount concurrently.
    commands = {
        "codex": "echo HEALTH_OK > health; while [ ! -e reviewed ]; do sleep .02; done",
        "qwen": "while [ ! -s health ]; do sleep .02; done; grep -q HEALTH_OK health; echo pass > tests-ok; while [ ! -e reviewed ]; do sleep .02; done",
        "claude": "while [ ! -s tests-ok ]; do sleep .02; done; grep -q pass tests-ok; echo yes > reviewed",
    }
    p = mount()
    clients = []
    try:
        for name, command in commands.items():
            clients.append(sp.Popen([exe, "join", "--name", name, "demo", "sh", "-ec", command]))
        for client in clients:
            assert client.wait(10) == 0
    finally:
        stop(p)
        for client in clients:
            if client.poll() is None:
                client.kill()
                client.wait()
    rows = events()["items"]
    assert [(r["name"], r["path"]) for r in rows if r["op"] == "WRITE"] == [
        ("codex", "health"), ("qwen", "tests-ok"), ("claude", "reviewed")]
    print("PASS simulated Ceph check by three shell members")


def large_history():
    cli("exec", "demo", sys.executable, "-c", """
import os
fd = os.open("large", os.O_CREAT | os.O_WRONLY)
for i in range(10000):
    os.write(fd, b"x")
os.close(fd)
""")
    page = events("--path", "large", "--limit", "1000")
    seen = []
    while True:
        assert not page["gaps"]
        seen.extend(r["seq"] for r in page["items"])
        if not page["has_more"]:
            break
        page = events("--path", "large", "--limit", "1000", "--after", page["next_cursor"])
    assert len(seen) == len(set(seen)) == 10001 and seen == sorted(seen)
    assert events("--stat", "--path", "large")["items"][0]["written_bytes"] == 10000
    if old:
        Path("copy").mkdir()
        for f in Path(".agentfs").glob("demo.db*"):
            shutil.copy2(f, Path("copy", f.name))
        assert cli("exec", "copy/demo.db", "wc", "-c", "large", binary=old).split()[0] == "10000"
    print("PASS 10000 writes, stable pagination and byte count")


def edges():
    p = mount()
    try:
        join("edges", """
import os
fd = os.open("gone", os.O_RDWR | os.O_CREAT)
os.write(fd, b"old")
os.unlink("gone")
with open("gone", "wb") as f:
    f.write(b"new")
assert os.write(fd, b"x") == 1
assert os.pread(fd, 4, 0) == b"oldx"
os.close(fd)
assert open("gone","rb").read()==b"new"
os.link("gone", "alias")
with open("alias","ab") as f:
    f.write(b"!")
os.unlink("alias")
os.mkdir("src")
os.mkdir("target")
open("target/data","wb").close()
try:
    os.rename("src", "target")
except OSError:
    pass
else:
    raise AssertionError("unexpected rename success")
with open("sparse", "w+b",buffering=0) as f:
    f.write(b'a'*8192)
    os.pwrite(f.fileno(), b'xyz',4095)
    assert f.seek(0,2) == 8192
    os.pwrite(f.fileno(), b'b',16384)
    f.seek(0)
    assert f.read()==b'a'*4095+b'xyz'+b'a'*4094+b'\\x00'*8192+b'b'
""")
    finally:
        stop(p)
    page = events()
    assert not page["gaps"]
    rows = page["items"]
    assert all(r["name"] == "edges" for r in rows)
    writes = [r for r in rows if r["op"] == "WRITE"]
    assert writes[0]["object_id"] != writes[1]["object_id"]
    assert writes[0]["object_id"] == writes[2]["object_id"]
    assert writes[2]["path"] is None and writes[2]["path_status"] == "unlinked"
    assert writes[3]["object_id"] == writes[1]["object_id"]
    assert writes[3]["path_status"] == "ambiguous"
    failed = [r for r in rows if r["result"] == "error"]
    assert any(r["op"] == "RENAME" and r["errno"] for r in failed), failed
    stats, = events("--stat")["items"]
    assert stats["failed"] == len(failed)
    assert stats["written_bytes"] == sum(r["written_bytes"] for r in writes if r["result"] == "ok")
    assert stats["paths"] == len({r[k] for r in rows if r["result"] == "ok"
                                  for k in ("path","new_path") if r.get(k)})
    with closing(sqlite3.connect("file:.agentfs/demo.db?mode=ro", uri=True)) as conn:
        assert not conn.execute("SELECT ino FROM fs_inode WHERE nlink=0").fetchall()
        assert not conn.execute("SELECT ino FROM fs_data EXCEPT SELECT ino FROM fs_inode").fetchall()
    print("PASS open unlink, recreate, hard links, failed rename, sparse overwrite and stats")


def modes():
    assert "--cached-events" in cli("exec", "--no-events", "--cached-events", "demo", "true", fail=True)
    p = mount("--cached-events")
    try:
        join("cache", "open('buffered','wb').write(b'data')")
        assert Path("mnt/buffered").read_bytes() == b"data"
    finally:
        stop(p)
    assert events("--sessions")[-1]["event_mode"] == "cached"
    data = events("--path", "buffered")["items"]
    assert data[0]["name"] == "cache"
    assert sum(r.get("written_bytes",0) for r in data)==4
    for r in data:
        if r.get("write_flags",0) & 1:
            assert r["reason"] == "writeback" and r["agent_id"] is None
    coverage = events("--stat", "--path", "buffered")["write_attribution"]
    assert coverage["event_mode"] == "cached"
    assert coverage["unknown_writeback"] == {"requests": 1, "bytes": 4}
    assert coverage["attributed_bytes_percent"] == 0
    assert coverage["other_unknown"]["bytes"] == 0
    assert "unknown/writeback" in cli("events", "demo", "--stat", "--path", "buffered")
    cli("exec", "--cached-events", "demo", "sh", "-c", "echo done > managed")
    assert events("--sessions")[-1]["event_mode"] == "cached"
    assert events("--path", "managed")["items"]
    print("PASS cached-events on managed and manual mounts")


def expired_cursor():
    p = mount()
    try:
        join("expire", "open('expire','wb').write(b'x')")
    finally:
        stop(p)
    after = events("--limit", "1")
    folder = Path("state/agentfs/events", after["workspace_id"], after["session_id"])
    file, = folder.glob("*.jsonl")
    file.unlink()
    assert events()["status"] == "incomplete"
    assert "Cursor expired" in cli("events", "demo", "--after", after["next_cursor"], fail=True)
    print("PASS expired cursor reports recoverable history gap")


def lifecycle():
    p = mount("--no-events")
    try:
        assert "disabled" in cli("events", "demo", fail=True)
        assert "disabled" in cli("conflicts", "demo", fail=True)
        assert "disabled" in cli("diff", "--live", "--stat", "--by-agent", "demo", fail=True)
        join("test", "open('ignore','w').close()")
    finally:
        stop(p)
    p = mount()
    join("a", "open('owned','w').close()")
    p.kill()
    p.wait(10)
    sp.run(["fusermount3", "-uz", "mnt"], check=True)
    assert events()["status"] == "incomplete"
    cli("exec", "demo", "true")
    if old:
        p = mount(binary=old)
        try:
            cli("join", "demo", "true")
            assert "Upgrade" in cli("events", "demo", fail=True)
        finally:
            stop(p)
    print("PASS disabled, crash recovery and protocol checks")


with tempfile.TemporaryDirectory() as work:
    os.chdir(work)
    os.environ.update(HOME=work, XDG_STATE_HOME=work+"/state")
    Path("base").mkdir()
    Path("base/script").write_bytes(b"base")
    Path("mnt").mkdir()
    cli("init", "demo", "--base", Path("base").resolve())
    db = Path(".agentfs/demo.db").stat()
    record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}/{db.st_dev}-{db.st_ino}.json")
    try:
        history()
        by_agent()
        watch_table()
        edges()
        modes()
        lifecycle()
        ceph_simulation()
        large_history()
        expired_cursor()
    finally:
        os.chdir("/")
