#[cfg(target_os = "linux")]
pub mod checkpoint;
pub mod completions;
#[cfg(target_os = "linux")]
pub mod content_diff;
pub mod fs;
pub mod init;
#[cfg(target_os = "linux")]
pub mod live_diff;
pub mod mcp_server;
pub mod migrate;
pub mod ps;
pub mod sync;
pub mod timeline;

#[cfg(unix)]
pub mod mount;
#[cfg(not(unix))]
#[path = "mount_stub.rs"]
pub mod mount;

mod run;

// Standalone NFS server command (Unix only)
#[cfg(unix)]
pub mod nfs;

// Exec command (Unix only)
#[cfg(unix)]
pub mod exec;

pub use mount::{mount, MountArgs, MountBackend};
pub use run::handle_run_command;

#[cfg(target_os = "linux")]
pub mod workspace;
