//! Linux local FUSE membership. Discovery only stats the resolved DB.
//! The live-diff sockets and the run sandbox have independent protocols.
mod client;
pub mod events;
mod server;
pub use client::{agents, launch};
pub use server::service;
pub(super) use server::{Claim, First};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventMode {
    #[default]
    Precise,
    Cached,
    Off,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct EventConfig {
    pub mode: EventMode,
    pub writable_handles: bool,
    pub enforce: bool,
}

impl EventConfig {
    pub fn new(disabled: bool, cached: bool, conflicts: Option<&str>) -> Self {
        let mode = if disabled {
            EventMode::Off
        } else if cached {
            EventMode::Cached
        } else {
            EventMode::Precise
        };
        Self {
            mode,
            writable_handles: conflicts.is_some(),
            enforce: conflicts == Some("enforce"),
        }
    }
}

const VERSION: u32 = 1;
const WAIT: Duration = Duration::from_secs(10);
const INACTIVE: &str =
    "No active mount for this DB and user. Start mount or exec with AgentFS fix7 or newer";

fn uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn directory() -> Result<PathBuf> {
    // Stable across terminals with different HOME, XDG_RUNTIME_DIR or TMPDIR.
    let path = PathBuf::from(format!("/tmp/agentfs-workspaces-{}", uid()));
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&path) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "Unsafe workspace directory: {}",
        path.display()
    );
    Ok(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    fn read(path: &Path) -> Result<Self> {
        let m = path.metadata()?;
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
        })
    }

    fn key(self) -> String {
        format!("{}-{}", self.dev, self.ino)
    }
    fn record(self) -> Result<PathBuf> {
        Ok(directory()?.join(self.key()).with_extension("json"))
    }
    fn socket(self) -> Result<PathBuf> {
        Ok(directory()?.join(self.key()).with_extension("sock"))
    }
}

fn start_ticks(pid: u32) -> Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // Field 2 (comm) may contain whitespace and closing parentheses.
    Ok(stat
        .rsplit_once(')')
        .context("invalid /proc stat")?
        .1
        .split_whitespace()
        .nth(19)
        .context("missing process start time")?
        .parse()?)
}

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    version: u32,
    session_id: String,
    db: PathBuf,
    identity: Identity,
    base: Option<String>,
    mountpoint: PathBuf,
    mount_identity: Identity,
    managed: bool,
    #[serde(default)]
    events_v1: bool,
    #[serde(default)]
    event_warning: Option<String>,
    pid: u32,
    start_ticks: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Member {
    agent_id: String,
    name: String,
    launcher_pid: u32,
    pid: u32,
    started_at: String,
    status: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    version: u32,
    session_id: String,
    identity: Identity,
    #[serde(default)]
    events: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<events::policy::Command>,
    // None is a read-only list request.
    name: Option<String>,
}

#[derive(Serialize, Deserialize)]
enum Response {
    Ready(Session),
    Agents(Vec<Member>),
    Events(serde_json::Value),
    Policy(serde_json::Value),
    Error(String),
}

// Length-prefixed JSON. Limit both allocations and stalled handshakes.
async fn send<T: Serialize>(socket: &mut UnixStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    timeout(WAIT, async {
        socket.write_u32(bytes.len().try_into()?).await?;
        socket.write_all(&bytes).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

async fn receive<T: serde::de::DeserializeOwned>(socket: &mut UnixStream) -> Result<T> {
    timeout(WAIT, async {
        let size = socket.read_u32().await? as usize;
        ensure!(size <= 1024 * 1024, "Oversized workspace message");
        let mut bytes = vec![0; size];
        socket.read_exact(&mut bytes).await?;
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await?
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 128 && !name.contains(char::is_control),
        "Invalid agent name (expected 1-128 bytes without control characters)"
    );
    Ok(())
}
