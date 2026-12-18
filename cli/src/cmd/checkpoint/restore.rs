use super::*;
use rustix::fs::{self as rfs, Mode, OFlags, RenameFlags, ResolveFlags, XattrFlags, CWD};
use std::os::fd::AsRawFd;

const ORIGIN: &str = "user.agentfs.origin";
const SIDECARS: &[&str] = &["-wal", "-shm", "-journal", "-info", "-mvlog"];

pub(super) fn origin(db: &str) -> Result<()> {
    let db = agentfs_sdk::AgentFSOptions::resolve(db)?.db_path()?;
    let mut buf = [0u8; 4096];
    let len = rfs::getxattr(&db, ORIGIN, &mut buf[..]).context("No readable checkpoint origin")?;
    let record: Value = serde_json::from_slice(&buf[..len])?;
    ensure!(
        record["version"] == 1,
        "Unsupported checkpoint origin version"
    );
    ensure!(
        record["workspace_id"] == events::workspace_id(Path::new(&db))?,
        "Origin belongs to another workspace"
    );
    println!("{}", serde_json::to_string(&record)?);
    Ok(())
}

// Pin the parent across staging and publication. Never follow a symlink in
// the output path, including a dangling symlink at a DB or sidecar name.
fn open_parent(parent: &Path) -> Result<File> {
    Ok(rfs::openat2(
        CWD,
        parent,
        OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .context("Output parent must be an existing directory without symlinks")?
    .into())
}

fn vacant(path: &Path, resolved: &Path) -> Result<()> {
    ensure!(
        !exists(path)?,
        "Output already exists: {}",
        resolved.display()
    );
    for suffix in SIDECARS {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        ensure!(
            !exists(Path::new(&sidecar))?,
            "Output sidecar already exists: {}{suffix}",
            resolved.display()
        );
    }
    Ok(())
}

pub(super) async fn restore(input: Input, output: &Path) -> Result<()> {
    let (dir, meta) = input.load()?;
    let name = output
        .file_name()
        .and_then(|v| v.to_str())
        .context("Invalid output filename")?;
    ensure!(
        output
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_bytes())
            && !SIDECARS.iter().any(|suffix| name.ends_with(suffix)),
        "Invalid output or reserved DB sidecar name"
    );
    let absolute = std::env::current_dir()?.join(output);
    let parent = absolute.parent().context("Missing output parent")?;
    let handle = open_parent(parent)?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    let target = pinned.join(name);
    let resolved = pinned.canonicalize()?.join(name);
    ensure!(
        rfs::fstatfs(&handle)?.f_type != libc::FUSE_SUPER_MAGIC,
        "Restore output cannot be on FUSE"
    );
    let checkpoint = dir.canonicalize()?;
    let mut protected = checkpoint.as_path();
    // A path under the standard store must not corrupt a sibling checkpoint
    // or be mistaken for a new entry by list.
    if let Some(work) = checkpoint.parent() {
        if work
            .file_name()
            .is_some_and(|n| n == meta.workspace_id.as_str())
        {
            protected = work;
            if let Some(store) = work.parent().filter(|p| p.ends_with("agentfs/checkpoints")) {
                protected = store;
            }
        }
    }
    ensure!(
        !resolved.starts_with(&meta.base.path) && !resolved.starts_with(protected),
        "Restore output must be outside BASE and the checkpoint directory"
    );
    ensure!(
        meta.source_db.as_ref() != Some(&resolved),
        "Restore output overlaps the source DB"
    );
    vacant(&target, &resolved)?;
    space(&pinned, meta.delta.bytes)
        .with_context(|| format!("Cannot stage restore in {}", parent.display()))?;
    meta.check_base()?;

    let tmp = temp_dir().tempdir_in(&pinned)?;
    let staged = tmp.path().join(DB);
    copy_verified(&dir, &meta, &staged).await?;
    ensure!(
        manifest::digest(&staged)? == meta.delta.sha256,
        "Staged DB changed during verification"
    );
    let id = events::workspace_id(&staged)?;
    ensure!(id != meta.workspace_id, "Expected a new workspace identity");
    let record = json!({
        "version": 1, "workspace_id": id, "source_workspace_id": meta.workspace_id,
        "checkpoint_id": meta.id, "checkpoint_name": meta.name,
        "delta_sha256": meta.delta.sha256, "restored_at": chrono::Utc::now().to_rfc3339(),
    });
    // Keep provenance separate from the SQLite bytes but publish it in the
    // same rename. A failed metadata write must never expose the new DB.
    let file = File::open(&staged)?;
    rfs::fsetxattr(
        &file,
        ORIGIN,
        &serde_json::to_vec(&record)?,
        XattrFlags::CREATE,
    )
    .context("Cannot save origin on the output filesystem (requires user xattrs)")?;
    file.sync_all().context("Could not sync staged restore")?;
    meta.check_base()?;
    let current = open_parent(parent)?.metadata()?;
    let held = handle.metadata()?;
    ensure!(
        (current.dev(), current.ino()) == (held.dev(), held.ino())
            && pinned.canonicalize()?.join(name) == resolved,
        "Output directory changed"
    );
    vacant(&target, &resolved)?;
    rfs::renameat_with(CWD, &staged, &handle, name, RenameFlags::NOREPLACE)
        .context("Failed to publish restore without replacement")?;
    drop(tmp);
    handle
        .sync_all()
        .context("Restored DB published but directory sync failed")?;
    println!(
        "Restored {} {} to {} (workspace {})",
        meta.name,
        meta.id,
        resolved.display(),
        id
    );
    Ok(())
}
