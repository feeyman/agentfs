"""Linux Fix9 CLI regression on disposable local FUSE workspaces."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import time
import uuid


def cli(*args, error=None, **overrides):
    p = sp.run([exe, *args], cwd=root, env={**env, **overrides}, capture_output=True, timeout=30)
    if error is None:
        assert p.returncode == 0, p
    else:
        assert p.returncode == 1 and error in p.stderr.decode(), p
    return p.stdout


def listing(*args):
    return json.loads(cli("checkpoint", "list", db, "--format", "json", *args))


def create(name, source="demo", **kwargs):
    return cli("checkpoint", "create", source, "--name", name, **kwargs)


def verify(*args, **kwargs):
    return cli("checkpoint", "verify", *args, **kwargs)


def source_bytes():
    return db.read_bytes(), wal.read_bytes()


def lifecycle():
    link = root / "alias.db"
    link.symlink_to(db)
    assert listing() == []
    create("../escape", error="Invalid checkpoint name")
    create("unsafe", error="outside BASE", XDG_STATE_HOME=str(base / "state"))
    assert not (base / "state").exists()
    for file in (db, wal):
        with file.open("rb") as held:
            fcntl.lockf(held, fcntl.LOCK_SH)
            create("busy", link, error="busy")
    for suffix in ("-info", "-journal", "-shm"):
        path = Path(str(db) + suffix)
        path.touch()
        create("unsupported", error="sidecar")
        path.unlink()
    assert not listing()
    create("initial")
    initial = Path(listing()[0]["path"])
    assert json.loads((initial / "manifest.json").read_bytes())["events"]["status"] == "missing"

    cli("exec", db, sys.executable, "-c", """
from pathlib import Path
Path("removed").unlink()
with open("data", "wb", buffering=0) as f:
    for i in range(500):
        f.write(i.to_bytes(4, "little"))
""")
    original = source_bytes()
    log = original[1]
    stride = 24 + int.from_bytes(log[8:12], "big")
    salts = {log[i+8:i+16] for i in range(32, len(log), stride)}
    assert len(salts) >= 2 and int.from_bytes(log[12:16], "big") > 0
    create("before", link)
    item, first = listing()
    assert item["name"] == "before" and item["status"] == "published"
    assert uuid.UUID(item["id"]) != uuid.UUID(first["id"])
    assert listing("--quick")[0]["status"] == "unchecked"
    point = Path(item["path"])
    assert point.stat().st_mode & 0o777 == 0o700
    assert {p.name for p in point.iterdir()} == {"manifest.json", "manifest.sha256", "delta.db"}
    delta = point / "delta.db"
    manifest = point / "manifest.json"
    raw = manifest.read_bytes()
    meta = json.loads(raw)
    assert meta["format_version"] == 1 and meta["workspace_id"] == point.parent.name
    assert meta["events"]["status"] == "ended" and meta["events"]["persisted"] >= 500
    assert meta["delta"]["sha256"] == hashlib.sha256(delta.read_bytes()).hexdigest()
    create("before", error=item["id"])
    verify(db, "before")
    verify(point)
    assert source_bytes() == original
    copy = root / "copy.db"
    shutil.copyfile(delta, copy)
    assert cli("fs", copy, "cat", "/data") == b"".join(i.to_bytes(4, "little") for i in range(500))
    cli("exec", copy, "test", "!", "-e", "removed")
    print("PASS multi-generation WAL, independent DB, whiteout, events, aliases, locks")

    for change in ("content", "mode", "link", "untracked"):
        if change == "content":
            (base / "original").write_bytes(b"other")
        elif change == "mode":
            (base / "original").chmod(0o755)
        elif change == "link":
            (base / "link").unlink()
            (base / "link").symlink_to("removed")
        else:
            (base / "new").touch()
        verify(point, error="BASE changed")
        reset_base()
    verify(point)
    manifest.write_text(json.dumps(dict(meta, format_version=99)))
    assert listing()[0]["status"] == "incompatible"
    verify(point, error="Unsupported checkpoint")
    manifest.write_bytes(raw + b" ")
    assert listing()[0]["status"] == "damaged"
    verify(point, error="Manifest SHA-256")
    manifest.write_bytes(raw)
    data = delta.read_bytes()
    delta.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
    assert listing()[0]["status"] == "damaged"
    verify(point, error="Delta SHA-256")
    delta.write_bytes(data)
    (point.parent / ".pending-orphan").mkdir()
    assert len(listing()) == 2
    db.rename(root / "hidden.db")
    verify(point)
    (root / "hidden.db").rename(db)
    print("PASS BASE drift, corrupt delta/manifest, versions, missing source, hidden staging")



def faults():
    original = source_bytes()
    existing = listing()
    # Corrupt an active frame. The physical last frame can be from an older generation.
    stride = 24 + int.from_bytes(original[1][8:12], "big")
    changed = bytearray(original[1])
    changed[32 + stride - 1] ^= 1
    for log, reason in [(original[1][:-1], "Partial WAL"), (changed, "unaccounted WAL")]:
        wal.write_bytes(log)
        create("invalid", error=reason)
        assert source_bytes() == (original[0], log)
        assert listing() == existing
    wal.write_bytes(original[1])

    # Slow the second scan enough to kill a creator while a stage is present.
    with (base / "zz-weight").open("wb") as f:
        f.truncate(128 * 1024 * 1024)
    store = Path(existing[0]["path"]).parent
    for name in ("interrupt", "drift"):
        old = set(store.iterdir())
        with sp.Popen([exe, "checkpoint", "create", db, "--name", name],
                      cwd=root, env=env, stderr=sp.PIPE) as p:
            try:
                for _ in range(5000):
                    if set(store.iterdir()) - old:
                        break
                    assert p.poll() is None, p.stderr.read()
                    time.sleep(.002)
                else:
                    raise TimeoutError("staging")
                if name == "interrupt":
                    p.kill()
                    assert p.wait(timeout=10) == -9
                else:
                    (base / "zzz-new").touch()
                    _, err = p.communicate(timeout=15)
                    assert p.returncode == 1 and b"BASE changed" in err, err
            finally:
                if p.poll() is None:
                    p.kill()
            assert not (store / name).exists() and listing() == existing
            assert source_bytes() == original
    reset_base()
    print("PASS bad active frame, short WAL, interrupted publication and concurrent BASE edit")


def crash():
    import errno
    import threading
    mount = root / "mnt"
    mount.mkdir()
    p = sp.Popen([exe, "mount", "-f", db, mount], cwd=root, env=env)
    ready = threading.Event()
    ack = []
    errors = []

    def write():
        try:
            with (mount / "stream").open("wb", buffering=0) as f:
                for i in range(10000):
                    chunk = i.to_bytes(4, "little") * 1024
                    assert f.write(chunk) == len(chunk)
                    ack.append(chunk)
                    if i == 50:
                        ready.set()
        except OSError as e:
            if e.errno not in (errno.EIO, errno.ENOTCONN, errno.ECONNABORTED):
                errors.append(e)
        except Exception as e:
            errors.append(e)

    try:
        for _ in range(500):
            if mount.is_mount():
                break
            assert p.poll() is None
            time.sleep(.02)
        else:
            raise TimeoutError("mount")
        create("live", root / "alias.db", error="mounted")
        writer = threading.Thread(target=write)
        writer.start()
        assert ready.wait(10)
        p.kill()
        assert p.wait(timeout=10) == -9
        writer.join(timeout=10)
        assert not writer.is_alive() and not errors and 51 <= len(ack) < 10000, errors
    finally:
        if p.poll() is None:
            p.kill()
            p.wait(timeout=10)
        sp.run(["fusermount3", "-uz", mount], check=True)
    original = source_bytes()
    create("unclean", error="Unclean workspace")
    assert source_bytes() == original and len(listing()) == 2
    cli("exec", db, "true")
    create("reopened")
    point = next(Path(x["path"]) for x in listing() if x["name"] == "reopened")
    copy = root / "stream.db"
    shutil.copyfile(point / "delta.db", copy)
    actual = cli("fs", copy, "cat", "/stream")
    assert actual.startswith(b"".join(ack)) and len(actual) in (len(ack)*4096, (len(ack)+1)*4096)
    print("PASS interrupted writer, stale claim refused, recovered blocks", len(ack))


def reset_base():
    if base.exists():
        shutil.rmtree(base)
    base.mkdir()
    (base / "original").write_bytes(b"hello")
    (base / "removed").touch()
    (base / "link").symlink_to("original")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("enable assertions")
    exe = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        base = root / "base"
        env = dict(os.environ, HOME=tmp, XDG_STATE_HOME=tmp + "/state", TMPDIR=tmp)
        reset_base()
        cli("init", "demo", "--base", base)
        db = root / ".agentfs/demo.db"
        wal = Path(str(db) + "-wal")
        lifecycle()
        faults()
        crash()
