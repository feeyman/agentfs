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
    return json.loads(cli("checkpoint", db, "list", "--format", "json", *args))


def create(name, source="demo", **kwargs):
    return cli("checkpoint", source, "create", "--name", name, **kwargs)


def verify(source, *args, **kwargs):
    return cli("checkpoint", source, "verify", *args, **kwargs)


def source_bytes():
    return db.read_bytes(), wal.read_bytes()


def command_order():
    assert b"<DB_OR_DIRECTORY> <COMMAND>" in cli("checkpoint", "--help")
    for op in ("create", "list", "verify", "restore", "origin"):
        assert f"<DB_OR_DIRECTORY> {op}".encode() in cli("checkpoint", "demo", op, "--help")
    # Use a separate DB so the compatibility check leaves lifecycle fixtures untouched.
    cli("init", "legacy", "--base", base)
    cli("checkpoint", "create", "--name", "old", "legacy")
    old = cli("checkpoint", "list", "legacy", "--format", "json")
    assert old == cli("checkpoint", "legacy", "list", "--format", "json")
    directory = json.loads(old)[0]["path"]
    assert cli("checkpoint", "verify", "legacy", "old") == cli("checkpoint", directory, "verify")
    assert cli("checkpoint", "verify", directory) == cli("checkpoint", "legacy", "verify", "old")
    out = root / "legacy copy.db"
    cli("checkpoint", "restore", "--output", out, directory)
    assert cli("checkpoint", "origin", out) == cli("checkpoint", out, "origin")
    cli("checkpoint", "restore", "legacy", "old", "--output", root / "legacy2.db")
    cli("init", "list", "--base", base)
    cli("checkpoint", "list", "create", "--name", "verify")
    cli("checkpoint", "list", "verify", "verify")
    print("PASS target-first checkpoint help, legacy CLI and action names as IDs")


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
    restore(copy, db, "before")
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
        restore(root / "rejected.db", point, error="BASE changed")
        assert not (root / "rejected.db").exists()
        reset_base()
    verify(point)
    manifest.write_text(json.dumps(dict(meta, format_version=99)))
    assert listing()[0]["status"] == "incompatible"
    verify(point, error="Unsupported checkpoint")
    restore(root / "rejected.db", point, error="Unsupported checkpoint")
    assert not (root / "rejected.db").exists()
    manifest.write_bytes(raw + b" ")
    assert listing()[0]["status"] == "damaged"
    verify(point, error="Manifest SHA-256")
    restore(root / "rejected.db", point, error="Manifest SHA-256")
    assert not (root / "rejected.db").exists()
    manifest.write_bytes(raw)
    data = delta.read_bytes()
    delta.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
    assert listing()[0]["status"] == "damaged"
    verify(point, error="Delta SHA-256")
    restore(root / "rejected.db", point, error="Delta SHA-256")
    assert not (root / "rejected.db").exists()
    delta.write_bytes(data)
    (point.parent / ".pending-orphan").mkdir()
    assert len(listing()) == 2
    restore(root / "rejected.db", point.parent / ".pending-orphan", error="Unpublished")
    db.rename(root / "hidden.db")
    verify(point)
    (root / "hidden.db").rename(db)
    print("PASS BASE drift, corrupt delta/manifest, versions, missing source, hidden staging")


def restore(output, source, *args, **kwargs):
    return cli("checkpoint", source, "restore", *args, "--output", output, **kwargs)


def recover():
    pending = set(root.glob(".pending-*"))
    point = Path(listing()[0]["path"])
    meta = json.loads((point / "manifest.json").read_bytes())
    checked = {p.name: p.read_bytes() for p in point.iterdir()}
    source = source_bytes()
    out = root / "restored.db"
    for suffix in ("", "-wal", "-journal", "-info", "-shm", "-mvlog"):
        conflict = Path(str(out) + suffix)
        conflict.write_bytes(b"untouched")
        restore(out, db, "before", error="already exists")
        assert conflict.read_bytes() == b"untouched"
        conflict.unlink()
        conflict.symlink_to(root / "missing")
        restore(out, point, error="already exists")
        assert conflict.is_symlink() and not (root / "missing").exists()
        conflict.unlink()
    os.link(db, out)
    restore(out, point, error="already exists")
    out.unlink()
    alias = root / "symdir"
    alias.symlink_to(root)
    restore(alias / "restored.db", point, error="without symlinks")
    restore(db, point, error="overlaps")
    restore(wal, point, error="reserved")
    restore(root / "alias.db", point, error="already exists")
    restore(base / "illegal.db", point, error="outside BASE")
    restore(point / "illegal.db", point, error="outside BASE")
    restore(point.parent / "initial" / "illegal.db", point, error="outside BASE")
    assert not out.exists() and source_bytes() == source

    # Edit the source after capture. A recovered DB must be independent of it.
    cli("exec", db, "sh", "-ec", "rm data; echo wrong > mistake")
    damaged = source_bytes()
    restore("./restored.db", "demo", "before")
    assert out.stat().st_mode & 0o777 == 0o600
    assert out.read_bytes() == checked["delta.db"] and not Path(str(out) + "-wal").exists()
    origin = json.loads(cli("checkpoint", out, "origin"))
    assert origin["source_workspace_id"] == meta["workspace_id"]
    assert origin["workspace_id"] != meta["workspace_id"]
    assert origin["checkpoint_id"] == meta["id"] and origin["checkpoint_name"] == "before"
    assert origin["delta_sha256"] == meta["delta"]["sha256"]
    assert not json.loads(cli("checkpoint", out, "list", "--format", "json"))
    cli("diff", "--stat", out)
    cli("exec", out, "sh", "-ec", "test ! -e removed; test ! -e mistake; echo new > fork")
    assert cli("fs", out, "cat", "/data") == b"".join(i.to_bytes(4, "little") for i in range(500))
    assert json.loads(cli("checkpoint", out, "origin")) == origin
    assert source_bytes() == damaged
    cli("exec", db, "sh", "-ec", "test ! -e data; test ! -e fork; grep -qx wrong mistake")
    cli("checkpoint", db, "origin", error="No readable checkpoint origin")

    # The source pair is completely absent, and its original path stays reserved.
    hidden = root / "hidden"
    db.parent.rename(hidden)
    try:
        restore(db, point, error="Output parent")
        db.parent.mkdir()
        restore(db, point, error="overlaps")
        db.parent.rmdir()
        other = root / "另一个工作区.db"
        restore(other, point)
        assert other.read_bytes() == checked["delta.db"]
        other_origin = json.loads(cli("checkpoint", other, "origin"))
        assert other_origin["checkpoint_id"] == origin["checkpoint_id"]
        assert other_origin["workspace_id"] != origin["workspace_id"]
    finally:
        hidden.rename(db.parent)
    assert checked == {p.name: p.read_bytes() for p in point.iterdir()}
    assert set(root.glob(".pending-*")) == pending
    print("PASS restore by name and directory, provenance, isolated edits, aliases and sidecars")


def restore_races():
    pending = set(root.glob(".pending-*"))
    # Competing attempts must publish exactly one verified DB.
    point = Path(listing()[0]["path"])
    dest = root / "race.db"
    args = [exe, "checkpoint", point, "restore", "--output", dest]
    with sp.Popen(args, env=env, stdout=sp.PIPE, stderr=sp.PIPE) as p:
        second = sp.run(args, env=env, capture_output=True, timeout=20)
        _, err = p.communicate(timeout=20)
        assert sorted([p.returncode, second.returncode]) == [0, 1], (err, second)
        assert b"already exists" in err + second.stderr or b"without replacement" in err + second.stderr
    assert dest.read_bytes() == (point / "delta.db").read_bytes()
    assert set(root.glob(".pending-*")) == pending
    print("PASS concurrent restore to a single destination")


def restore_failures():
    point = Path(listing()[0]["path"])
    original = source_bytes()
    pending = set(root.glob(".pending-*"))
    # No xattr or DB should survive a failed metadata write or disk flush.
    if not shutil.which("strace") or sp.run(
        ["strace", "-e", "inject=fsync:error=ENOSPC", "true"], capture_output=True
    ).returncode:
        print("SKIP filesystem fault injection (strace unavailable)")
        return
    for syscall, err, message in [
        ("fsetxattr", "EOPNOTSUPP", b"Cannot save origin"),
        ("fsync", "ENOSPC", b"Could not sync staged restore"),
    ]:
        output = root / "failed.db"
        p = sp.run(["strace", "-e", "trace=" + syscall, "-e", f"inject={syscall}:error={err}",
                    exe, "checkpoint", point, "restore", "--output", output],
                   env=env, cwd=root, capture_output=True, timeout=30)
        assert p.returncode == 1 and message in p.stderr and b"INJECTED" in p.stderr, p
        assert not output.exists() and source_bytes() == original
        assert set(root.glob(".pending-*")) == pending
    print("PASS origin write failure and ENOSPC at staged DB sync")


def cramped_filesystem():
    # Never consume the host's available disk. Restrict this mount to a
    # disposable child namespace and skip it where unshare is unavailable.
    if not shutil.which("unshare") or sp.run(["unshare", "-m", "true"], capture_output=True).returncode:
        print("SKIP isolated tmpfs (mount namespace unavailable)")
        return
    point = Path(listing()[0]["path"])
    source = source_bytes()
    target = root / "limited"
    target.mkdir()
    sp.run(["unshare", "--mount", "--propagation", "private", "sh", "-ec", """
        mount -t tmpfs -o size=64k,mode=700 tmpfs "$1"
        if msg=$("$2" checkpoint "$3" restore --output "$1/out.db" 2>&1); then exit 1; fi
        echo "$msg" | grep -F "Insufficient space"
        test -z "$(ls -A "$1")"
        umount "$1"
    """, "check-space", target, exe, point], env=env, check=True, timeout=20)
    assert source_bytes() == source
    print("PASS low-space refusal on isolated 64 KiB tmpfs")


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
        with sp.Popen([exe, "checkpoint", db, "create", "--name", name],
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
    restore(copy, point)
    actual = cli("fs", copy, "cat", "/stream")
    assert actual.startswith(b"".join(ack)) and len(actual) in (len(ack)*4096, (len(ack)+1)*4096)
    print("PASS interrupted writer, stale claim refused, recovered blocks", len(ack))


def remount_order():
    # HostFS numbers are allocated on first lookup. A copied file's old
    # number must never replace the new session's first directory inode.
    (base / "config").mkdir()
    (base / "config/entry").write_text("child")
    cli("exec", db, "sh", "-ec", "echo changed > original")
    script = "test -d config; grep -qx changed original; grep -qx child config/entry"
    cli("exec", db, "sh", "-ec", script)
    create("remount")
    out = root / "remount.db"
    restore(out, db, "remount")
    cli("exec", out, "sh", "-ec", script)
    print("PASS remount and restore with different BASE lookup order")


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
        command_order()
        lifecycle()
        faults()
        recover()
        restore_races()
        restore_failures()
        cramped_filesystem()
        crash()
        remount_order()
