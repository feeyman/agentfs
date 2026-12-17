"""Opt-in live provider integration. Uses only synthetic input in a temporary overlay."""
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

exe = Path(sys.argv[1]).resolve()
clients = {
    "codex": ["codex", "exec", "--skip-git-repo-check", "--sandbox", "workspace-write"],
    "qwen": ["qwen", "--approval-mode", "auto-edit", "-p"],
    "claude": ["claude", "--allowedTools", "Read,Write", "-p"],
}


def check(work):
    env = dict(os.environ, XDG_STATE_HOME=str(work / "state"), PWD=str(work))

    def run(*args):
        return sp.check_output([exe, *args], cwd=work, env=env, text=True, timeout=15)

    base = work / "base"
    base.mkdir()
    (base / "health").write_text("HEALTH_OK\n")
    mount = work / "mnt"
    mount.mkdir()
    run("init", "demo", "--base", str(base))
    server = sp.Popen([exe, "mount", "--foreground", "demo", mount], cwd=work, env=env)
    jobs = {}
    verified = set()
    try:
        for _ in range(200):
            if os.path.ismount(mount) and (mount / "health").exists():
                break
            assert server.poll() is None
            time.sleep(.05)
        assert os.path.ismount(mount)
        for name, cli in clients.items():
            prompt = (f"AgentFS integration check. Read only ./health in the current directory. "
                      f"Create ./{name}.result containing the single line {name}= followed "
                      "immediately by the health value. Use only local file tools in this directory. "
                      "Do not touch other files or run other tasks. Reply DONE.")
            jobs[name] = sp.Popen([exe, "join", "--name", name, "demo", *cli, prompt],
                                  cwd=work, env=env, stdin=sp.DEVNULL)
        active = set()
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline and any(p.poll() is None for p in jobs.values()):
            names = {m["name"] for m in json.loads(run("agents", "demo", "--format", "json"))}
            if len(names) > len(active):
                active = names
                print("Simultaneous members", sorted(active), flush=True)
            time.sleep(.25)
        for name, p in jobs.items():
            print(name, "exit", p.poll(), "result exists", (mount / f"{name}.result").is_file())
        for name, p in jobs.items():
            path = f"{name}.result"
            if p.poll() == 0 and (mount / path).is_file():
                assert (mount / path).read_text().strip() == f"{name}=HEALTH_OK"
                assert not (base / path).exists()
                verified.add(name)
    finally:
        for p in jobs.values():
            if p.poll() is None:
                p.terminate()
                p.wait(10)
        server.terminate()
        server.wait(10)
    for name in sorted(verified):
        result = json.loads(run("events", "demo", "--format", "json", "--path", f"{name}.result"))
        assert result["status"] == "ended"
        assert any(r["name"] == name and r["result"] == "ok" and r["op"] in ("RENAME", "WRITE")
                   for r in result["items"]), name
        print("PASS attributed real client result", name)
    assert active == set(clients), "clients did not overlap"
    assert verified == set(clients), f"Missing successful results {sorted(set(clients) - verified)}"
    print("PASS real CLI clients and attributable results")


with tempfile.TemporaryDirectory() as work:
    check(Path(work))
