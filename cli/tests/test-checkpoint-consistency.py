"""Fix9 experiment on disposable Linux FUSE overlays. Run with BIN and checkpoint_probe."""
from contextlib import contextmanager, ExitStack
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess as sp
import sys
import tempfile
import time


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def manifest(root):
    result = {}
    for path in sorted(root.rglob("*")):
        mode = path.lstat().st_mode
        if stat.S_ISLNK(mode):
            data = os.readlink(path)
        elif stat.S_ISREG(mode):
            data = digest(path)
        else:
            assert stat.S_ISDIR(mode), path
            data = None
        result[str(path.relative_to(root))] = [mode, data]
    return result


def populate(view):
    (view / "stale.conf").unlink()
    (view / "ceph.conf").write_text("cluster=demo\n")
    (view / "ceph_health_check.sh").write_text(
        '#!/bin/sh\ngrep -qx cluster=demo ceph.conf && echo HEALTH_OK\n')
    (view / "ceph_health_check.sh").chmod(0o755)
    (view / "tests").mkdir()
    (view / "tests/run_tests.sh").write_text(
        'set -eu\ntest "$(./ceph_health_check.sh)" = HEALTH_OK\n'
        'test ! -e stale.conf\ntest -L current\ncmp current ceph.conf\n')
    (view / "current").symlink_to("ceph.conf")
    (view / "empty").touch()
    long_dir = view / ("巡检" * 30) / ("日志" * 30)
    long_dir.mkdir(parents=True)
    (long_dir / "数据.bin").write_bytes(bytes(range(256)) * 40)


def wal(db):
    return db.with_name(db.name + "-wal")


def key(db):
    st = db.stat()
    return f"{st.st_dev}-{st.st_ino}"


@contextmanager
def exclusive(db):
    # Mirror workspace::Claim's Linux reservation before taking Turso-compatible
    # POSIX locks. Closing ANY fd for an inode here would release its locks.
    db = db.resolve(strict=True)
    identity = key(db)
    with socket.socket(socket.AF_UNIX) as claim, ExitStack() as stack:
        claim.bind(f"\0agentfs.workspace.{os.geteuid()}.{identity}")
        files = []
        for path in (db, wal(db)):
            if path == wal(db) and not path.exists():
                continue
            f = stack.enter_context(path.open("r+b"))
            fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            files.append(f)
        assert key(db) == identity
        yield files


def freeze(db, directory):
    with exclusive(db) as files:
        for f, suffix in zip(files, ("", "-wal")):
            with (directory / ("frozen.db" + suffix)).open("xb") as out:
                shutil.copyfileobj(f, out)
                assert out.tell() == os.fstat(f.fileno()).st_size


def expect_busy(db, root, reason):
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        try:
            freeze(db, Path(tmp))
        except OSError as e:
            assert e.errno == reason, e
            assert not list(Path(tmp).iterdir())
        else:
            raise AssertionError(f"captured a busy workspace: {db}")


@contextmanager
def mounted(exe, db, mount, kill=False, legacy=False, options=()):
    record = Path(f"/tmp/agentfs-workspaces-{os.geteuid()}/{key(db)}.json")
    p = sp.Popen([exe, "mount", "-f", *options, db, mount])
    try:
        for _ in range(500):
            assert p.poll() is None, p.returncode
            if mount.is_mount() and (legacy or record.exists()):
                break
            time.sleep(.02)
        else:
            raise TimeoutError("mount")
        yield
    finally:
        if legacy and mount.is_mount():
            sp.run(["fusermount3", "-u", mount], check=True)
        elif kill:
            p.kill()
        else:
            p.terminate()
        try:
            p.wait(timeout=10)
        finally:
            if p.poll() is None:
                p.kill()
                p.wait(timeout=10)
            # stat() may return ENOTCONN after SIGKILL.
            if p.returncode == -9 or mount.is_mount():
                sp.run(["fusermount3", "-uz", mount], check=True)
        assert p.returncode == (-9 if kill else 0), p.returncode


def contenders(exe, db, root, legacy):
    # Try a new managed mount through an alias, then bypass workspace discovery.
    alias = root / "alias.db"
    with exclusive(db):
        for args, error in [(("exec", alias, "true"), "already mounted or starting"),
                            (("fs", db, "ls", "/"), "locked")]:
            p = sp.run([exe, *args], capture_output=True, text=True, timeout=15)
            assert p.returncode != 0 and error in p.stderr.lower(), p
    if legacy:
        with mounted(legacy, db, root / "mnt", legacy=True):
            expect_busy(alias, root, errno.EAGAIN)
        print("PASS Fix6 mount blocks capture", flush=True)
    # Independent processes may only hold one of the two file locks.
    holder = """
import fcntl, sqlite3, sys
if sys.argv[2] == 'sqlite':
    conn = sqlite3.connect(sys.argv[1] + '?mode=ro', uri=True)
    conn.execute('BEGIN')
    conn.execute('SELECT count(*) FROM fs_inode').fetchone()
else:
    f = open(sys.argv[1], 'rb')
    fcntl.lockf(f, fcntl.LOCK_SH | fcntl.LOCK_NB)
print('ready', flush=True)
sys.stdin.read()
"""
    # Keep SQLite's shared-memory file off the source workspace.
    clone = root / "reader.db"
    shutil.copyfile(db, clone)
    shutil.copyfile(wal(db), wal(clone))
    for path, mode in [(db, "lock"), (wal(db), "lock"), (clone.as_uri(), "sqlite")]:
        with sp.Popen([sys.executable, "-c", holder, path, mode], stdin=sp.PIPE,
                      stdout=sp.PIPE) as child:
            try:
                assert child.stdout.readline() == b"ready\n"
                expect_busy(clone if mode == "sqlite" else db, root, errno.EAGAIN)
            finally:
                child.communicate(timeout=10)
        assert child.returncode == 0


def damaged_wal(probe, frozen):
    for fault, message in [("short", "partial WAL frame"), ("flip", "unaccounted WAL frames")]:
        with tempfile.TemporaryDirectory(dir=frozen.parent) as tmp:
            copy = Path(tmp) / "frozen.db"
            shutil.copyfile(frozen, copy)
            shutil.copyfile(wal(frozen), wal(copy))
            with wal(copy).open("r+b") as f:
                f.seek(-1, os.SEEK_END)
                if fault == "short":
                    f.truncate()
                else:
                    byte = f.read(1)[0]
                    f.seek(-1, os.SEEK_END)
                    f.write(bytes([byte ^ 1]))
            p = sp.run([probe], cwd=tmp, capture_output=True, text=True, timeout=30)
            assert p.returncode != 0 and message in p.stderr, p
            print(f"rejected {fault}: {message}", flush=True)


def check_view(view, expected):
    actual = manifest(view)
    assert actual == expected, {name: (expected.get(name), actual.get(name))
                                for name in actual.keys() | expected.keys()
                                if actual.get(name) != expected.get(name)}
    assert not os.path.lexists(view / "stale.conf")


def experiment(exe, probe, root, kill, legacy):
    base = root / "base"
    mount = root / "mnt"
    work = root / "checkpoint"
    for d in (base, mount, work):
        d.mkdir()
    (base / "ceph.conf").write_text("cluster=old\n")
    (base / "stale.conf").write_text("removed in overlay\n")
    (base / "unchanged").write_text("from BASE\n")
    start = time.perf_counter()
    before = manifest(base)
    scan_ms = (time.perf_counter() - start) * 1000
    reference = shutil.copytree(base, root / "expected")
    populate(reference)
    expected = manifest(reference)
    (root / "expected.json").write_text(json.dumps(expected, ensure_ascii=False))
    db = root / ".agentfs/demo.db"
    sp.run([exe, "init", "demo", "--base", base], check=True, timeout=30)
    alias = root / "alias.db"
    alias.symlink_to(db)
    with mounted(exe, db, mount, kill):
        populate(mount)
        check_view(mount, expected)
        expect_busy(alias, root, errno.EADDRINUSE)

    # No DB client may reopen the source between SIGKILL and capture.
    source = manifest(db.parent)
    assert wal(db).stat().st_size > 32
    freeze(alias, work)
    frozen = work / "frozen.db"
    assert digest(frozen) == digest(db) and digest(wal(frozen)) == digest(wal(db))
    sp.run([probe], cwd=work, check=True, timeout=30)
    output = work / "probe/output.db"
    assert not wal(output).exists() or wal(output).stat().st_size == 0
    assert manifest(db.parent) == source and manifest(base) == before

    # Negative control: discard the WAL on an isolated third copy.
    bad = root / "missing-wal.db"
    shutil.copyfile(frozen, bad)
    p = sp.run([exe, "fs", bad, "cat", "/ceph.conf"], capture_output=True, timeout=15)
    assert p.returncode != 0 and not p.stdout, p
    print("omitted WAL:", p.stderr.decode().strip(), flush=True)

    damaged_wal(probe, frozen)
    contenders(exe, db, root, legacy)
    with mounted(exe, db, mount):
        check_view(mount, expected)
        (mount / "ceph.conf").unlink()
        (mount / "ceph_health_check.sh").write_text("exit 1\n")
        (mount / "mistake").touch()
        damaged = manifest(mount)
        assert "ceph.conf" not in damaged and "mistake" in damaged
    after = manifest(db.parent)

    # Offline copy with a drained WAL. Restore to a new inode without sidecars.
    restored = root / "restored.db"
    with exclusive(output) as files, restored.open("xb") as out:
        shutil.copyfileobj(files[0], out)
    assert key(restored) != key(db) and digest(restored) == digest(output)
    with mounted(exe, restored, mount):
        check_view(mount, json.loads((root / "expected.json").read_text()))
        sp.run(["bash", "tests/run_tests.sh"], cwd=mount, check=True, timeout=10)
    assert manifest(db.parent) == after
    with mounted(exe, db, mount):
        assert manifest(mount) == damaged
    assert manifest(base) == before
    print("PASS", "SIGKILL" if kill else "clean", f"entries={len(expected)}",
          f"base_ms={scan_ms:.3f}", f"db={frozen.stat().st_size}",
          f"wal={wal(frozen).stat().st_size}", f"output={output.stat().st_size}",
          flush=True)


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) != 3:
        sys.exit("usage: python3 test-checkpoint-consistency.py BIN CHECKPOINT_PROBE")
    exe, probe = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    print(sp.check_output([exe, "--version"], text=True).strip(), digest(exe), flush=True)
    legacy = Path(os.environ["FIX6"]).resolve(strict=True) if os.getenv("FIX6") else None
    original = Path.cwd()
    for kill in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            os.environ.update(HOME=tmp, XDG_STATE_HOME=tmp + "/state")
            os.chdir(root)
            try:
                experiment(exe, probe, root, kill, legacy)
            finally:
                os.chdir(original)
