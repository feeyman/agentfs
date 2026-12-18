//! Offline snapshots of Linux local overlays. Format v1 contains one
//! self-contained delta database, bound to the content of its host BASE.
mod database;
mod manifest;
mod restore;
use super::workspace::{self, events};
use anyhow::{bail, ensure, Context, Result};
use manifest::{Base, Manifest};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const DB: &str = "delta.db";
const VERSION: u64 = 1;

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Save an offline overlay after all members have exited.
    Create {
        db: String,
        #[arg(long)]
        name: String,
    },
    /// List checkpoints and check their file digests without opening the source DB.
    List {
        db: String,
        #[arg(long, default_value="table",value_parser=["table","json"])]
        format: String,
        /// Skip hashing the delta files.
        #[arg(long)]
        quick: bool,
    },
    /// Check the manifest, database and BASE. Omit NAME to supply a checkpoint directory.
    Verify(Input),
    /// Restore to a new local DB without replacing the source or an existing file.
    Restore {
        #[command(flatten)]
        input: Input,
        /// New DB path in an existing directory outside BASE and the checkpoint.
        #[arg(long)]
        output: PathBuf,
    },
    /// Print the restored workspace's origin as JSON.
    Origin { db: String },
}

#[derive(Debug, clap::Args)]
pub struct Input {
    /// Agent ID or DB path with NAME, or a checkpoint directory alone.
    db_or_directory: String,
    name: Option<String>,
}

impl Input {
    fn load(self) -> Result<(PathBuf, Manifest)> {
        let (dir, expected) = match self.name {
            Some(name) => {
                valid_name(&name)?;
                let (_, id, root) = locate(&self.db_or_directory)?;
                (root.join(&name), Some((id, name)))
            }
            None => (PathBuf::from(self.db_or_directory), None),
        };
        ensure!(
            !dir.canonicalize()?
                .file_name()
                .is_some_and(|n| n.as_encoded_bytes().starts_with(b".pending-")),
            "Unpublished checkpoint directory"
        );
        let meta = manifest::load(&dir)?;
        if let Some((id, name)) = expected {
            ensure!(
                meta.workspace_id == id && meta.name == name,
                "Checkpoint identity mismatch"
            );
        }
        meta.check_delta(&dir, true)?;
        Ok((dir, meta))
    }
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn new_file(path: &Path) -> Result<File> {
    Ok(File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn space(path: &Path, bytes: u64) -> Result<()> {
    let s = rustix::fs::statvfs(path)?;
    ensure!(
        s.f_bavail.saturating_mul(s.f_frsize) >= bytes.saturating_add(65536),
        "Insufficient space in {}",
        path.display()
    );
    Ok(())
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && !name.starts_with('.')
            && !name.contains(['/', '\\'])
            && !name.contains(char::is_control)
            && name.trim() == name,
        "Invalid checkpoint name"
    );
    Ok(())
}

fn locate(db: &str) -> Result<(PathBuf, String, PathBuf)> {
    let path =
        PathBuf::from(agentfs_sdk::AgentFSOptions::resolve(db)?.db_path()?).canonicalize()?;
    let id = events::workspace_id(&path)?;
    let state = dirs::state_dir().context("No state directory")?;
    ensure!(
        !state
            .components()
            .any(|p| p == std::path::Component::ParentDir),
        "Unsafe state path"
    );
    let parent = state
        .ancestors()
        .find(|p| p.exists())
        .context("Missing state parent")?;
    let root = parent
        .canonicalize()?
        .join(state.strip_prefix(parent)?)
        .join("agentfs/checkpoints")
        .join(&id);
    Ok((path, id, root))
}

fn private(dir: &Path) -> Result<()> {
    let m = dir.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == nix::unistd::geteuid().as_raw() && m.mode() & 0o077 == 0,
        "Unsafe checkpoint directory {}",
        dir.display()
    );
    Ok(())
}

fn init_store(root: &Path, base: &Path) -> Result<()> {
    let mut dirs = vec![];
    for dir in root.ancestors() {
        if exists(dir)? {
            ensure!(dir.canonicalize()? == dir, "Unsafe checkpoint path");
            ensure!(
                rustix::fs::statfs(dir)?.f_type != libc::FUSE_SUPER_MAGIC,
                "Checkpoint storage cannot be on FUSE"
            );
            break;
        }
        dirs.push(dir);
    }
    ensure!(
        !root.starts_with(base),
        "Checkpoint storage must be outside BASE"
    );
    for dir in dirs.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => private(dir)?,
            r => r?,
        }
        File::open(dir.parent().unwrap())?.sync_all()?;
    }
    private(root.parent().unwrap())?;
    private(root)
}

fn temp_dir() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder
        .permissions(fs::Permissions::from_mode(0o700))
        .prefix(".pending-");
    builder
}

async fn create(db: &str, name: &str) -> Result<()> {
    valid_name(name)?;
    let (path, id, root) = locate(db)?;
    let mut source = database::Source::acquire(&path, &id)?;
    let dest = root.join(name);
    if exists(&dest)? {
        let prior = manifest::load(&dest)
            .map(|m| m.id)
            .unwrap_or_else(|_| "unknown".into());
        bail!("Checkpoint {name} already exists (ID {prior})");
    }
    ensure!(
        rustix::fs::statfs(std::env::temp_dir())?.f_type != libc::FUSE_SUPER_MAGIC,
        "Temporary directory cannot be on FUSE"
    );
    let scratch = temp_dir().tempdir()?;
    let frozen = scratch.path().join(DB);
    let base_path = source.snapshot(&frozen).await?;
    ensure!(
        !path.starts_with(&base_path),
        "Source DB must be outside BASE"
    );
    ensure!(
        !scratch.path().canonicalize()?.starts_with(&base_path),
        "Temporary directory must be outside BASE"
    );
    let base = Base::scan(&base_path)?;
    init_store(&root, &base_path)?;
    let bytes = frozen.metadata()?.len();
    space(&root, bytes)?;
    let stage = temp_dir().tempdir_in(&root)?;
    let delta = stage.path().join(DB);
    let mut file = new_file(&delta)?;
    ensure!(
        io::copy(&mut File::open(&frozen)?, &mut file)? == bytes,
        "Short delta copy"
    );
    file.sync_all()?;
    drop(file);
    let meta = Manifest::new(&id, &path, name, base, bytes, manifest::digest(&frozen)?);
    meta.save(stage.path())?;
    drop(scratch);
    let meta = manifest::load(stage.path())?;
    meta.check_delta(stage.path(), true)?;
    // A fresh connection must read the standalone DB without its original WAL.
    verify_database(stage.path(), &meta).await?;
    meta.check_base()?;
    meta.check_delta(stage.path(), false)?;
    source.check(&id)?;
    File::open(stage.path())?.sync_all()?;
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, stage.path(), CWD, &dest, RenameFlags::NOREPLACE)
        .context("Could not publish checkpoint without replacement")?;
    File::open(&root)?
        .sync_all()
        .context("Checkpoint published but directory sync failed")?;
    println!("Created {} {} {}", name, meta.id, dest.display());
    Ok(())
}

async fn verify_database(dir: &Path, meta: &Manifest) -> Result<()> {
    let tmp = temp_dir().tempdir()?;
    space(tmp.path(), meta.delta.bytes)?;
    copy_verified(dir, meta, &tmp.path().join(DB)).await
}

async fn copy_verified(dir: &Path, meta: &Manifest, path: &Path) -> Result<()> {
    let mut source = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(DB))?;
    ensure!(source.metadata()?.is_file(), "Expected regular delta file");
    let mut dest = new_file(path)?;
    ensure!(
        io::copy(&mut source, &mut dest).context("Could not copy checkpoint delta")?
            == meta.delta.bytes,
        "Delta length mismatch"
    );
    drop(dest);
    ensure!(
        manifest::digest(path)? == meta.delta.sha256,
        "Delta SHA-256 mismatch"
    );
    ensure!(
        database::inspect(path, None).await? == meta.base.path,
        "Overlay BASE path mismatch"
    );
    Ok(())
}

fn list(db: &str, format: &str, quick: bool) -> Result<()> {
    let (_, id, root) = locate(db)?;
    let mut rows = vec![];
    if exists(&root)? {
        private(&root)?;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let mut row = json!({"name":name,"path":path,"status":"damaged"});
            let result = (|| -> Result<()> {
                let meta = manifest::load(&path)?;
                row["id"] = json!(meta.id);
                row["created_at"] = json!(meta.created_at);
                ensure!(
                    meta.workspace_id == id && meta.name == name,
                    "Checkpoint identity mismatch"
                );
                meta.check_delta(&path, quick)?;
                row["status"] = json!(if quick { "unchecked" } else { "published" });
                Ok(())
            })();
            if let Err(e) = result {
                if e.is::<manifest::Unsupported>() {
                    row["status"] = json!("incompatible");
                }
                row["error"] = json!(format!("{e:#}"));
            }
            rows.push(row);
        }
    }
    rows.sort_by_key(|r| r["name"].as_str().unwrap().to_owned());
    if format == "json" {
        println!("{}", serde_json::to_string(&rows)?);
    } else {
        println!("STATUS  ID  NAME  DIRECTORY");
        for r in rows {
            println!(
                "{}  {}  {}  {}",
                r["status"].as_str().unwrap(),
                r["id"].as_str().unwrap_or("-"),
                r["name"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            );
        }
    }
    Ok(())
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Create { db, name } => create(&db, &name).await,
        Command::List { db, format, quick } => list(&db, &format, quick),
        Command::Restore { input, output } => restore::restore(input, &output).await,
        Command::Origin { db } => restore::origin(&db),
        Command::Verify(input) => {
            let (dir, meta) = input.load()?;
            verify_database(&dir, &meta).await?;
            meta.check_base()?;
            println!("Verified {} {}", meta.name, meta.id);
            Ok(())
        }
    }
}
