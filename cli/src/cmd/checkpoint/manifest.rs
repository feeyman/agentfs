use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;

const ALGORITHM: &str = "sha256-tree-v1";
const METHOD: &str = "turso-offline-full-truncate";

pub(super) fn digest(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    let mut f = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "Expected regular file");
    io::copy(&mut f, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Base {
    pub path: PathBuf,
    algorithm: String,
    sha256: String,
    entries: u64,
    git_head: Option<String>,
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

// Hash raw Unix names in directory order, length-prefixed to avoid ambiguity.
// Never descend through symlinks. Include untracked and ignored files too.
fn walk(root: &Path, path: &Path, hash: &mut Sha256, count: &mut u64) -> Result<()> {
    let m = path.symlink_metadata()?;
    field(hash, path.strip_prefix(root)?.as_os_str().as_bytes());
    hash.update(m.mode().to_be_bytes());
    if m.is_dir() {
        let mut children = fs::read_dir(path)?
            .map(|e| e.map(|v| v.path()))
            .collect::<io::Result<Vec<_>>>()?;
        children.sort();
        for child in children {
            *count += 1;
            walk(root, &child, hash, count)?;
        }
    } else if m.is_symlink() {
        field(hash, fs::read_link(path)?.as_os_str().as_bytes());
    } else if m.is_file() {
        field(hash, digest(path)?.as_bytes());
    } else {
        bail!("Unsupported BASE entry {}", path.display());
    }
    Ok(())
}

impl Base {
    pub fn scan(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute() && path.is_dir() && path.canonicalize()? == path,
            "Missing or changed BASE {}",
            path.display()
        );
        let mut hash = Sha256::new();
        let mut entries = 0;
        walk(path, path, &mut hash, &mut entries).context("BASE scan failed")?;
        let git_head = git2::Repository::open(path)
            .ok()
            .and_then(|repo| repo.head().ok()?.target().map(|v| v.to_string()));
        Ok(Self {
            path: path.to_owned(),
            algorithm: ALGORITHM.into(),
            sha256: format!("{:x}", hash.finalize()),
            entries,
            git_head,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Delta {
    path: String,
    method: String,
    pub bytes: u64,
    pub sha256: String,
    integrity: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Manifest {
    format_version: u64,
    agentfs_version: String,
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub workspace_id: String,
    // Absent on dev.1 checkpoints.
    #[serde(default)]
    pub source_db: Option<PathBuf>,
    pub base: Base,
    pub delta: Delta,
    events: Value,
}

impl Manifest {
    pub fn new(
        id: &str,
        source: &Path,
        name: &str,
        base: Base,
        bytes: u64,
        sha256: String,
    ) -> Self {
        Self {
            format_version: VERSION,
            agentfs_version: env!("AGENTFS_VERSION").into(),
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            created_at: chrono::Utc::now().to_rfc3339(),
            workspace_id: id.into(),
            source_db: Some(source.to_owned()),
            base,
            delta: Delta {
                path: DB.into(),
                method: METHOD.into(),
                bytes,
                sha256,
                integrity: "ok".into(),
            },
            events: events::checkpoint_position(id)
                .unwrap_or_else(|_| json!({"status":"unavailable"})),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        let sum = format!("{:x}", Sha256::digest(&bytes));
        for (name, data) in [
            ("manifest.json", bytes.as_slice()),
            ("manifest.sha256", sum.as_bytes()),
        ] {
            let mut f = new_file(&dir.join(name))?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        Ok(())
    }

    pub fn check_delta(&self, dir: &Path, quick: bool) -> Result<()> {
        let path = dir.join(DB);
        let m = path.symlink_metadata()?;
        ensure!(
            m.is_file() && m.nlink() == 1 && m.len() == self.delta.bytes,
            "Invalid delta file or length"
        );
        ensure!(
            quick || digest(&path)? == self.delta.sha256,
            "Delta SHA-256 mismatch"
        );
        Ok(())
    }

    pub fn check_base(&self) -> Result<()> {
        ensure!(
            Base::scan(&self.base.path)? == self.base,
            "BASE changed since checkpoint scan"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Unsupported;
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unsupported checkpoint format version")
    }
}
impl std::error::Error for Unsupported {}

pub(super) fn load(dir: &Path) -> Result<Manifest> {
    private(dir)?;
    let read = |name: &str| -> Result<Vec<u8>> {
        let path = dir.join(name);
        let m = path.symlink_metadata()?;
        ensure!(m.is_file() && m.len() <= 65536, "Invalid {name}");
        Ok(fs::read(path)?)
    };
    let bytes = read("manifest.json")?;
    let value: Value = serde_json::from_slice(&bytes)?;
    if value["format_version"]
        .as_u64()
        .context("Missing format version")?
        != VERSION
    {
        return Err(Unsupported.into());
    }
    ensure!(
        read("manifest.sha256")? == format!("{:x}", Sha256::digest(&bytes)).as_bytes(),
        "Manifest SHA-256 mismatch"
    );
    let m: Manifest = serde_json::from_value(value)?;
    valid_name(&m.name)?;
    Uuid::parse_str(&m.id)?;
    ensure!(
        m.workspace_id.len() == 64
            && m.workspace_id.bytes().all(|b| b.is_ascii_hexdigit())
            && m.source_db.as_ref().is_none_or(|p| p.is_absolute())
            && m.delta.path == DB
            && m.delta.method == METHOD
            && m.delta.integrity == "ok"
            && m.base.algorithm == ALGORITHM
            && m.base.path.is_absolute(),
        "Invalid checkpoint metadata"
    );
    Ok(m)
}
