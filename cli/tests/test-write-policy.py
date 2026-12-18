"""Linux FUSE policy integration tests and shared three-member exercise."""
from contextlib import contextmanager, ExitStack
import errno
import json
import os
from pathlib import Path
import runpy
import select
import subprocess as sp
import sys
import tempfile
import time

mounted = runpy.run_path(str(Path(__file__).with_name("test-checkpoint-consistency.py")))["mounted"]
exe = Path(sys.argv[1]).resolve()
db = Path(".agentfs/demo.db")
mnt = Path("mnt")
worker = """
import json, os, sys, time, subprocess
from pathlib import Path
print('ready', flush=True)
for line in sys.stdin:
    try:
        exec(json.loads(line))
        response = dict(value=globals().pop('result', None))
    except OSError as e:
        response = dict(errno=e.errno)
    print(json.dumps(response), flush=True)
"""


def cli(*args, fail=False):
    p = sp.run([exe, *args], capture_output=True, text=True, timeout=20)
    assert (p.returncode != 0) == fail, (args, p.stdout, p.stderr)
    return p.stderr if fail else p.stdout


class Agent:
    def __init__(self, name):
        self.p = sp.Popen([exe, "join", "--name", name, db, sys.executable, "-u", "-c", worker],
                          text=True, stdin=sp.PIPE, stdout=sp.PIPE)

    def line(self):
        assert select.select([self.p.stdout], [], [], 20)[0], "worker timeout"
        response = self.p.stdout.readline()
        assert response, self.p.poll()
        return response.strip()

    def start(self, code):
        self.p.stdin.write(json.dumps(code) + "\n")
        self.p.stdin.flush()

    def finish(self, denied=False):
        data = json.loads(self.line())
        if denied:
            assert data == {"errno": errno.EACCES}, data
        else:
            assert "errno" not in data, data
        return data.get("value")

    def run(self, code, denied=False):
        self.start(code)
        return self.finish(denied)

    def close(self):
        self.p.stdin.close()
        try:
            assert self.p.wait(8) == 0
        finally:
            if self.p.poll() is None:
                self.p.kill()
                self.p.wait(5)


@contextmanager
def workspace():
    old = os.getcwd()
    with tempfile.TemporaryDirectory() as root:
        os.chdir(root)
        os.environ.update(HOME=root, XDG_STATE_HOME=root + "/state")
        try:
            mnt.mkdir()
            Path("base").mkdir()
            Path("base/protected").write_text("original")
            cli("init", "demo", "--base", Path("base").resolve())
            yield
        finally:
            os.chdir(old)


@contextmanager
def team(mode):
    options = [] if mode == "off" else ["--conflicts", mode]
    with mounted(exe, db, mnt, options=options), ExitStack() as stack:
        agents = []
        for name in ("codex", "qwen", "claude"):
            agent = Agent(name)
            stack.callback(agent.close)
            assert agent.line() == "ready"
            agents.append(agent)
        yield agents


def policy(*args):
    return json.loads(cli("policy", db, *args))


def rules(**mapping):
    ids = {m["name"]: m["agent_id"] for m in policy("status")["members"]}
    Path("rules.json").write_text(json.dumps({"grants": [
        {"agent_id": ids[name], "write": paths} for name, paths in mapping.items()]}))


def publish(**mapping):
    rules(**mapping)
    preview = policy("preview", "rules.json")
    result = policy("apply", "rules.json", "--confirm", preview["confirm"])
    assert result["members"] == preview["members"]
    assert result["revision"] == preview["revision"] + 1
    return result["revision"]


def metadata(path):
    s = path.stat()
    return s.st_mode, s.st_size, s.st_uid, s.st_gid, s.st_mtime_ns, s.st_ctime_ns, s.st_nlink


def test():
    with workspace():
        assert "precise" in cli("exec", "--conflicts", "enforce", "--cached-events", db, "true", fail=True)
        with team("warn"):
            assert "enforce" in cli("policy", db, "status", fail=True)
        with team("enforce") as (dev, qa, reader):
            assert policy("status")["revision"] == 0
            dev.run("os.mkdir('src')", denied=True)
            for paths in (["src", "src/a"], ["src", "src"], [""], ["/abs"], ["a/../b"], ["a//b"], ["a/"]):
                rules(codex=paths)
                cli("policy", db, "preview", "rules.json", fail=True)
            rules(codex=["src"], qwen=["src/test"])
            assert "Overlapping" in cli("policy", db, "preview", "rules.json", fail=True)
            rules(codex=["src"])
            old = policy("preview", "rules.json")
            rules(codex=["tests"])
            assert "Preview changed" in cli("policy", db, "apply", "rules.json", "--confirm", old["confirm"], fail=True)
            assert publish(codex=["src"], qwen=["tests"]) == 1
            dev.run("os.mkdir('src'); f=open('src/file','w+b', buffering=0); f.write(b'data')")
            qa.run("os.mkdir('tests'); g=open('tests/file','w+b', buffering=0); g.write(b'ok')")
            dev.run("os.mkdir('src-extra')", denied=True)
            dev.run("os.rename('src/file','tests/file')", denied=True)
            dev.run("os.rename('tests/file','src/file')", denied=True)
            dev.run("os.link('tests/file','src/alias')", denied=True)
            dev.run("os.link('src/file','tests/alias')", denied=True)
            dev.run("os.link('src/file','src/alias'); os.pwrite(f.fileno(), b'data', 0)")
            dev.run("os.symlink('../tests/file','src/sym')")
            dev.run("open('src/sym','wb')", denied=True)
            assert reader.run("result=Path('src/file').read_text()") == "data"
            assert reader.run("result=Path('tests/file').read_text()") == "ok"
            path = mnt / "src/file"
            before = metadata(path)
            for code in ("open('src/file','wb')", "os.truncate('src/file',0)", "os.unlink('src/file')",
                         "os.chmod('src/file',0o777)", "os.utime('src/file')", "os.mkdir('src/forbidden')",
                         "os.rmdir('tests')", "os.rename('src/file','src/new')", "os.symlink('file','src/new')",
                         "open('protected','wb')", "open('src/created','wb')"):
                reader.run(code, denied=True)
            try:
                (mnt / "src/unknown").write_text("no")
                raise AssertionError("unregistered writer admitted")
            except PermissionError:
                pass
            assert metadata(path) == before and path.read_bytes() == b"data"
            dev.run("""
import mmap
try:
    mm=mmap.mmap(f.fileno(), 4, access=mmap.ACCESS_WRITE)
except OSError:
    pass
else:
    mm.close()
    raise AssertionError('shared writable mmap is not supported')
""")
            assert publish(codex=["src/file"], qwen=["tests"]) == 2
            dev.run("os.write(f.fileno(),b'X')", denied=True)
            dev.run("os.ftruncate(f.fileno(),0)", denied=True)
            dev.run("os.unlink('src/file')", denied=True)
            assert policy("rollback", "--revision", "2")["revision"] == 3
            dev.run("os.pwrite(f.fileno(), b'data', 0)")
            assert publish(qwen=["tests"]) == 4
            assert "Stale" in cli("policy", db, "rollback", "--revision", "2", fail=True)
            dev.start("""
errors=[]
for i in range(128):
    try: os.pwrite(f.fileno(), b'X', 0)
    except OSError as e: errors.append(e.errno)
result=errors
""")
            qa.start("result=sum(os.pwrite(g.fileno(),b'ok',0) for i in range(128))")
            assert dev.finish() == [errno.EACCES] * 128 and qa.finish() == 256
            dev.run("f.close()")
            qa.run("g.close()")
            assert path.read_bytes() == b"data" and (mnt / "tests/file").read_bytes() == b"ok"
            assert (mnt / "protected").read_text() == "original"
            assert reader.run(f"result=subprocess.run([{str(exe)!r},'policy',{str(db.resolve())!r},'rollback','--revision','4'],capture_output=True).returncode") != 0
            assert policy("status")["revision"] == 4
        events = json.loads(cli("events", db, "--limit", "1000", "--format", "json"))["items"]
        denied = [e for e in events if "policy_reason" in e]
        assert all(e["errno"] == errno.EACCES and "policy_revision" in e for e in denied)
        assert len([e for e in denied if e["op"] == "WRITE" and e["policy_revision"] == 4]) == 128
        assert {"unknown_member", "outside_grant", "read_only"} <= {e["policy_reason"] for e in denied}
        with team("enforce") as (dev, _, _):
            assert policy("status")["revision"] == 0
            dev.run("open('src/file','wb')", denied=True)
            assert "offline" in cli("policy", db, "preview", "rules.json", fail=True)
        print("PASS grant validation, preview binding, revocation, rollback, aliases, metadata, mixed writes, session isolation")


if __name__ == "__main__":
    test()
