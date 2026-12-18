use crate::fuser::{
    consts::{
        FUSE_ASYNC_READ, FUSE_CACHE_SYMLINKS, FUSE_NO_OPENDIR_SUPPORT, FUSE_PARALLEL_DIROPS,
        FUSE_WRITEBACK_CACHE,
    },
    fuse_forget_one, FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request,
};
use agentfs_sdk::error::Error as SdkError;
use agentfs_sdk::filesystem::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFSOCK};
use agentfs_sdk::{BoxedFile, FileSystem, Stats, TimeChange};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    ffi::OsStr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::Runtime;
use tracing;

/// Convert an SDK error to an errno code for FUSE replies.
///
/// If the error is a filesystem-specific FsError, returns the appropriate
/// errno code (ENOENT, EEXIST, ENOTDIR, etc.). Database busy errors and
/// connection pool timeouts return EAGAIN to signal the caller should retry.
/// Otherwise falls back to EIO.
fn error_to_errno(e: &SdkError) -> i32 {
    match e {
        SdkError::Fs(fs_err) => fs_err.to_errno(),
        SdkError::Io(io_err) => io_err.raw_os_error().unwrap_or(libc::EIO),
        SdkError::Database(turso::Error::Busy(_)) => libc::EAGAIN,
        SdkError::ConnectionPoolTimeout => libc::EAGAIN,
        _ => libc::EIO,
    }
}

/// Maximize the file descriptor limit by raising the soft limit to the hard limit.
///
/// This helps avoid "too many open files" errors when passthrough filesystems
/// cache O_PATH file descriptors for inode handles. Unlike raising the hard limit,
/// this does not require root privileges.
fn maximize_fd_limit() {
    let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
    if result == 0 {
        let old_soft = lim.rlim_cur;
        lim.rlim_cur = lim.rlim_max;
        let result = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
        if result == 0 {
            tracing::debug!("Raised fd limit from {} to {}", old_soft, lim.rlim_max);
        } else {
            tracing::warn!(
                "Failed to raise fd limit: {}",
                std::io::Error::last_os_error()
            );
        }
    } else {
        tracing::warn!(
            "Failed to get fd limit: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Cache entries never expire — we use deferred kernel cache invalidation
/// (via Notifier::inval_entry) after mutations to keep the dcache consistent.
/// This is safe because we are the only writer to the filesystem.
const TTL: Duration = Duration::MAX;

/// Options for mounting an agent filesystem via FUSE.
#[derive(Debug, Clone)]
pub struct FuseMountOptions {
    /// The mountpoint path.
    pub mountpoint: PathBuf,
    /// Automatically unmount when the process exits.
    pub auto_unmount: bool,
    /// Allow root to access the mount.
    pub allow_root: bool,
    /// Allow other system users to access the mount.
    /// Requires 'user_allow_other' in /etc/fuse.conf for non-root users.
    pub allow_other: bool,
    /// Filesystem name shown in mount output.
    pub fsname: String,
    /// User ID to report for all files (defaults to current user).
    pub uid: Option<u32>,
    /// Group ID to report for all files (defaults to current group).
    pub gid: Option<u32>,
}

/// Tracks an open file handle
struct OpenFile {
    /// The file handle from the filesystem layer.
    file: BoxedFile,
    tracked: bool,
}

const MAX_BATCH: usize = 8;
// Only retry a dry nonblocking read while a small batch is forming.
// Start the budget once, never extend it for subsequent arrivals.
const BATCH_GRACE: Duration = Duration::from_micros(12);
const MAX_BATCH_WRITE: usize = 64 * 1024;

// A second open file need not be an active writer. Use the kernel TID
// only to choose the fast path, never to assign ownership to events.
#[derive(Default)]
struct Writers {
    last: Option<u32>,
    remaining: usize,
    recent: [u32; MAX_BATCH],
}

impl Writers {
    fn awaiting_peers(&self, pending: usize) -> bool {
        if !(1..4).contains(&pending) {
            return false;
        }
        // A recent TID can already be idle, so this is only a hint.
        pending
            < self
                .recent
                .iter()
                .enumerate()
                .filter(|(i, tid)| !self.recent[..*i].contains(tid))
                .count()
    }

    fn observe(&mut self, tid: u32) -> bool {
        if self.remaining == 0 && self.last == Some(tid) {
            return false;
        }
        if self.last.replace(tid).is_some_and(|last| last != tid) {
            self.remaining = MAX_BATCH;
        } else {
            self.remaining = self.remaining.saturating_sub(1);
        }
        if self.remaining > 0 {
            self.recent.rotate_right(1);
            self.recent[0] = tid;
        } else {
            self.recent = [tid; MAX_BATCH];
        }
        self.remaining > 0
    }
}

struct PendingWrite {
    file: BoxedFile,
    offset: u64,
    data: Vec<u8>,
    event: Option<crate::cmd::workspace::events::WriteEvent>,
    reply: ReplyWrite,
    _permit: Option<crate::cmd::workspace::events::policy::Permit>,
}

// Start writeback of dirty WAL pages ahead of Turso's periodic header
// sync. This hint never replaces a transaction, sync or FUSE reply.
// An isolated writer commits each request separately. Wake the worker
// less often here, keeping the shorter cadence for concurrent batches.
const SINGLE_WAL_INTERVAL: usize = 25;
const BATCH_WAL_INTERVAL: usize = 20;
const WAL_HINT_BYTES: i64 = 8 * 1024 * 1024;

#[derive(Default, Debug, PartialEq)]
struct WalStats {
    submitted: u64,
    disabled: bool,
}

pub(crate) struct WalHint {
    // Even a failed spawn or early worker exit must keep this descriptor
    // alive until after the database handles, to preserve POSIX locks.
    _file: Arc<std::fs::File>,
    count: usize,
    tx: Option<std::sync::mpsc::SyncSender<()>>,
    worker: Option<std::thread::JoinHandle<WalStats>>,
    merged: u64,
}

impl WalHint {
    pub(crate) fn open(path: &str) -> Option<Self> {
        if std::env::var("AGENTFS_WAL_WRITEBACK").as_deref() == Ok("0") {
            return None;
        }
        Self::from_wal(&format!("{path}-wal"))
    }

    fn from_wal(path: &str) -> Option<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        if !std::fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        Some(Self::start(file, |wal| {
            use std::os::fd::AsRawFd;
            // Bound the work even when a long-lived reader prevents WAL
            // recycling. The kernel may still stall this worker on busy disks.
            // SAFETY: the worker holds the file throughout this pointer-free call.
            let rc = unsafe {
                libc::sync_file_range(
                    wal.as_raw_fd(),
                    0,
                    WAL_HINT_BYTES,
                    libc::SYNC_FILE_RANGE_WRITE,
                )
            };
            if rc != 0 {
                tracing::debug!(
                    "WAL writeback hint disabled: {}",
                    std::io::Error::last_os_error()
                );
            }
            rc == 0
        }))
    }

    fn start(
        file: std::fs::File,
        mut hint: impl FnMut(&std::fs::File) -> bool + Send + 'static,
    ) -> Self {
        let file = Arc::new(file);
        let wal = file.clone();
        // Every hint covers the same range. Keep at most one queued
        // behind the active call. No data or event records cross this queue.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("agentfs-wal".into())
            .spawn(move || {
                let mut stats = WalStats::default();
                while rx.recv().is_ok() {
                    if !hint(&wal) {
                        stats.disabled = true;
                        break;
                    }
                    stats.submitted += 1;
                }
                stats
            });
        Self::attach(file, tx, worker)
    }

    fn attach(
        file: Arc<std::fs::File>,
        tx: std::sync::mpsc::SyncSender<()>,
        worker: std::io::Result<std::thread::JoinHandle<WalStats>>,
    ) -> Self {
        let worker = worker
            .inspect_err(|err| tracing::debug!("WAL worker unavailable: {err}"))
            .ok();
        Self {
            _file: file,
            count: 0,
            tx: worker.is_some().then_some(tx),
            worker,
            merged: 0,
        }
    }

    fn committed(&mut self, interval: usize) {
        use std::sync::mpsc::TrySendError;
        let Some(tx) = &self.tx else {
            return;
        };
        self.count += 1;
        // Carry partial progress across changes of mode. A switch to a
        // shorter interval can put count above the new threshold.
        if self.count < interval {
            return;
        }
        self.count = 0;
        match tx.try_send(()) {
            Ok(()) => (),
            Err(TrySendError::Full(())) => self.merged += 1,
            Err(TrySendError::Disconnected(())) => self.tx = None,
        }
    }

    fn stop(&mut self) -> WalStats {
        // Disconnect before joining so queued work drains and recv exits.
        self.tx.take();
        self.worker
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or(WalStats {
                submitted: 0,
                disabled: true,
            })
    }
}

impl Drop for WalHint {
    fn drop(&mut self) {
        self.stop();
    }
}

struct AgentFSFuse {
    batch: bool,
    pending: Vec<PendingWrite>,
    deadline: Option<std::time::Instant>,
    buffers: [Vec<u8>; MAX_BATCH],
    writers: Writers,
    counts: Option<[u64; MAX_BATCH + 1]>,
    events: crate::cmd::workspace::events::Capture,
    fs: Arc<dyn FileSystem>,
    runtime: Runtime,
    /// Maps file handle -> open file state
    open_files: Arc<Mutex<HashMap<u64, OpenFile>>>,
    /// Next file handle to allocate
    next_fh: AtomicU64,
    // Close after all database handles. Closing a second descriptor for
    // the WAL earlier can release Turso's process-scoped POSIX lock.
    wal: Option<WalHint>,
}

// Keep the permit until the mutation finishes, even on early returns.
macro_rules! authorize {
    ($check:expr, $reply:expr) => {
        match $check {
            Ok(permit) => permit,
            Err(()) => {
                $reply.error(libc::EACCES);
                return;
            }
        }
    };
}

impl Filesystem for AgentFSFuse {
    fn batch_writes(&self) -> bool {
        self.writers.remaining > 0
    }

    fn retry_writes(&self) -> bool {
        self.writers.awaiting_peers(self.pending.len())
            && self
                .deadline
                .is_some_and(|end| std::time::Instant::now() < end)
    }

    fn drain_writes(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.deadline = None;
        if let Some(counts) = &mut self.counts {
            counts[self.pending.len()] += 1;
        }
        let result = if let [w] = &self.pending[..] {
            self.runtime
                .block_on(w.file.pwrite(w.offset, &w.data))
                .map(|_| None)
        } else {
            let writes: smallvec::SmallVec<[_; MAX_BATCH]> = self
                .pending
                .iter()
                .map(|w| {
                    (
                        w.file
                            .as_agentfs_file()
                            .expect("native handle checked at enqueue"),
                        w.offset,
                        w.data.as_slice(),
                    )
                })
                .collect();
            self.runtime
                .block_on(agentfs_sdk::filesystem::agentfs::AgentFSFile::write_batch(
                    &writes,
                ))
                .map(Some)
        };
        for (i, w) in self.pending.drain(..).enumerate() {
            let errno = match &result {
                Ok(None) => 0,
                Ok(Some(outcomes)) => outcomes[i].as_ref().err().map(error_to_errno).unwrap_or(0),
                Err(err) => error_to_errno(err),
            };
            self.events.finish_write(w.event, errno);
            self.buffers[i] = w.data;
            if errno == 0 {
                w.reply.written(self.buffers[i].len() as u32);
                if !self.buffers[i].is_empty() {
                    if let Some(wal) = &mut self.wal {
                        wal.committed(BATCH_WAL_INTERVAL);
                    }
                }
            } else {
                w.reply.error(errno);
            }
        }
    }

    fn destroy(&mut self) {
        if let Some(counts) = self.counts {
            eprintln!("batch counts {counts:?}");
            if let Some(wal) = &mut self.wal {
                let stats = wal.stop();
                eprintln!(
                    "wal hints {} disabled {} merged {}",
                    stats.submitted, stats.disabled, wal.merged
                );
            }
        }
    }

    /// Initialize the filesystem and enable performance optimizations.
    ///
    /// - Async read: allows the kernel to issue multiple read requests in parallel,
    ///   improving throughput for concurrent file access.
    /// - Writeback caching: allows the kernel to buffer writes and flush them
    ///   later, significantly improving write performance for small writes.
    /// - Parallel dirops: allows concurrent lookup() and readdir() on the same
    ///   directory, improving performance for parallel file access patterns.
    /// - Cache symlinks: caches readlink responses, avoiding repeated round-trips
    ///   for symlink resolution.
    /// - No opendir support: skips opendir/releasedir calls since we don't track
    ///   directory handles, reducing round-trips for directory operations.
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        tracing::debug!("FUSE::init");
        // Delayed page-cache requests lose the originating process identity.
        let writeback = if self.events.recorder.enabled()
            && self.events.recorder.mode == crate::cmd::workspace::EventMode::Precise
        {
            0
        } else {
            FUSE_WRITEBACK_CACHE
        };
        let _ = config.add_capabilities(
            FUSE_ASYNC_READ
                | writeback
                | FUSE_PARALLEL_DIROPS
                | FUSE_CACHE_SYMLINKS
                | FUSE_NO_OPENDIR_SUPPORT,
        );
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────
    // Name Resolution & Attributes
    // ─────────────────────────────────────────────────────────────

    /// Looks up a directory entry by name within a parent directory.
    ///
    /// Resolves `name` under the directory identified by `parent` inode.
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        tracing::debug!("FUSE::lookup: parent={}, name={:?}", parent, name);

        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self
            .runtime
            .block_on(async move { fs.lookup(parent as i64, &name_owned).await });

        match result {
            Ok(Some(stats)) => {
                let attr = fillattr(&stats);
                self.events.remember(parent, name, attr.ino);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                reply.entry(&TTL, &attr, 0);
            }
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Retrieves file attributes for a given inode.
    ///
    /// Returns metadata (size, permissions, timestamps, etc.) for the file or
    /// directory identified by `ino`. Root inode (1) is handled specially.
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        tracing::debug!("FUSE::getattr: ino={}", ino);

        let fs = self.fs.clone();
        let result = self
            .runtime
            .block_on(async move { fs.getattr(ino as i64).await });

        match result {
            Ok(Some(stats)) => reply.attr(&TTL, &fillattr(&stats)),
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Reads the target of a symbolic link.
    ///
    /// Returns the path that the symlink points to. This is called by operations
    /// like `ls -l` to display symlink targets.
    fn readlink(&mut self, _req: &Request, ino: u64, reply: ReplyData) {
        tracing::debug!("FUSE::readlink: ino={}", ino);

        let fs = self.fs.clone();
        let result = self
            .runtime
            .block_on(async move { fs.readlink(ino as i64).await });

        match result {
            Ok(Some(target)) => reply.data(target.as_bytes()),
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Sets file attributes, handling truncate and chmod operations.
    ///
    /// Currently `size` changes (truncate) and `mode` changes (chmod) are supported.
    /// Other attribute changes (uid, gid, timestamps) are accepted but ignored.
    fn setattr(
        &mut self,
        req: &Request,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<crate::fuser::TimeOrNow>,
        mtime: Option<crate::fuser::TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        tracing::debug!(
            "FUSE::setattr: ino={}, mode={:?}, uid={:?}, gid={:?}, size={:?}",
            ino,
            mode,
            uid,
            gid,
            size
        );

        let _permit = authorize!(
            self.events.allow_inode(
                req.pid(),
                ino,
                if size.is_some() {
                    "TRUNCATE"
                } else {
                    "SETATTR"
                }
            ),
            reply
        );
        // Handle chmod
        if let Some(new_mode) = mode {
            let fs = self.fs.clone();
            let result = self
                .runtime
                .block_on(async move { fs.chmod(ino as i64, new_mode).await });

            if let Err(e) = result {
                reply.error(error_to_errno(&e));
                return;
            }
        }

        // Handle chown
        if uid.is_some() || gid.is_some() {
            let fs = self.fs.clone();
            let result = self
                .runtime
                .block_on(async move { fs.chown(ino as i64, uid, gid).await });

            if let Err(e) = result {
                reply.error(error_to_errno(&e));
                return;
            }
        }

        // Handle truncate
        if let Some(new_size) = size {
            let event = self.events.io(
                req.pid(),
                ino,
                fh,
                false,
                || serde_json::json!({"op":"TRUNCATE","size":new_size}),
            );
            let result = if let Some(fh) = fh {
                // Use file handle if available (ftruncate)
                let file = {
                    let open_files = self.open_files.lock();
                    open_files.get(&fh).map(|f| f.file.clone())
                };

                if let Some(file) = file {
                    self.runtime
                        .block_on(async move { file.truncate(new_size).await })
                } else {
                    self.events.finish(event, None, None, libc::EBADF);
                    reply.error(libc::EBADF);
                    return;
                }
            } else {
                // Open file and truncate via file handle
                let fs = self.fs.clone();
                self.runtime.block_on(async move {
                    let file = fs.open(ino as i64, libc::O_RDWR).await?;
                    file.truncate(new_size).await
                })
            };

            self.events.finish(
                event,
                None,
                None,
                result.as_ref().err().map(error_to_errno).unwrap_or(0),
            );
            if let Err(e) = result {
                reply.error(error_to_errno(&e));
                return;
            }
        }

        // Handle atime/mtime changes (utimensat)
        if atime.is_some() || mtime.is_some() {
            let new_atime = match atime {
                Some(crate::fuser::TimeOrNow::SpecificTime(t)) => {
                    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                    TimeChange::Set(dur.as_secs() as i64, dur.subsec_nanos())
                }
                Some(crate::fuser::TimeOrNow::Now) => TimeChange::Now,
                None => TimeChange::Omit,
            };
            let new_mtime = match mtime {
                Some(crate::fuser::TimeOrNow::SpecificTime(t)) => {
                    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                    TimeChange::Set(dur.as_secs() as i64, dur.subsec_nanos())
                }
                Some(crate::fuser::TimeOrNow::Now) => TimeChange::Now,
                None => TimeChange::Omit,
            };
            let fs = self.fs.clone();
            let result = self
                .runtime
                .block_on(async move { fs.utimens(ino as i64, new_atime, new_mtime).await });
            if let Err(e) = result {
                reply.error(error_to_errno(&e));
                return;
            }
        }

        // Return updated attributes
        let fs = self.fs.clone();
        let result = self
            .runtime
            .block_on(async move { fs.getattr(ino as i64).await });

        match result {
            Ok(Some(stats)) => reply.attr(&TTL, &fillattr(&stats)),
            Ok(None) => reply.error(libc::ENOENT),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    // ─────────────────────────────────────────────────────────────
    // Directory Operations
    // ─────────────────────────────────────────────────────────────

    /// Reads directory entries for the given inode.
    ///
    /// Returns "." and ".." entries followed by the directory contents.
    /// Each entry's inode is cached for subsequent lookups.
    ///
    /// Uses readdir_plus to fetch entries with stats in a single query,
    /// avoiding N+1 database queries.
    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        tracing::debug!("FUSE::readdir: ino={}, offset={}", ino, offset);

        let fs = self.fs.clone();
        let entries_result = self
            .runtime
            .block_on(async move { fs.readdir_plus(ino as i64).await });

        let entries = match entries_result {
            Ok(Some(entries)) => entries,
            Ok(None) => {
                reply.error(libc::ENOENT);
                return;
            }
            Err(e) => {
                reply.error(error_to_errno(&e));
                return;
            }
        };

        // Determine parent inode for ".." entry
        // In the inode-based API we don't track parent relationships directly.
        // The kernel tracks this information and will resolve ".." correctly.
        // We use 1 (root) as a fallback which is safe since the kernel
        // won't actually use this value for path resolution.
        let parent_ino = 1u64;

        let mut all_entries = vec![
            (ino, FileType::Directory, "."),
            (parent_ino, FileType::Directory, ".."),
        ];

        // Process entries with stats already available (no N+1 queries!)
        for entry in &entries {
            let kind = if entry.stats.is_directory() {
                FileType::Directory
            } else if entry.stats.is_symlink() {
                FileType::Symlink
            } else {
                FileType::RegularFile
            };

            all_entries.push((entry.stats.ino as u64, kind, entry.name.as_str()));
        }

        for (i, entry) in all_entries.iter().enumerate().skip(offset as usize) {
            if reply.add(entry.0, (i + 1) as i64, entry.1, entry.2) {
                break;
            }
        }
        reply.ok();
    }

    /// Reads directory entries with full attributes for the given inode.
    ///
    /// This is an optimized version that returns both directory entries and
    /// their attributes in a single call, reducing kernel/userspace round trips.
    /// Uses readdir_plus to fetch entries with stats in a single database query.
    fn readdirplus(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectoryPlus,
    ) {
        tracing::debug!("FUSE::readdirplus: ino={}, offset={}", ino, offset);

        let fs = self.fs.clone();
        let entries_result = self
            .runtime
            .block_on(async move { fs.readdir_plus(ino as i64).await });

        let entries = match entries_result {
            Ok(Some(entries)) => entries,
            Ok(None) => {
                reply.error(libc::ENOENT);
                return;
            }
            Err(e) => {
                reply.error(error_to_errno(&e));
                return;
            }
        };

        // Get current directory stats for "."
        let fs = self.fs.clone();
        let dir_stats = self
            .runtime
            .block_on(async move { fs.getattr(ino as i64).await })
            .ok()
            .flatten();

        // Determine parent inode and stats for ".." entry
        // In the inode-based API we don't track parent relationships directly.
        // Use root's stats for ".." as a fallback - the kernel handles proper ".." resolution.
        let (parent_ino, parent_stats) = if ino == 1 {
            (1u64, dir_stats.clone()) // Root's parent is itself
        } else {
            // Use root inode as fallback for parent
            let fs = self.fs.clone();
            let parent_stats = self
                .runtime
                .block_on(async move { fs.getattr(1).await })
                .ok()
                .flatten();
            (1u64, parent_stats)
        };

        // Build the entries list with full attributes
        let mut offset_counter = 0i64;

        // Add "." entry
        if offset <= offset_counter {
            if let Some(ref stats) = dir_stats {
                let attr = fillattr(stats);
                if reply.add(ino, offset_counter + 1, ".", &TTL, &attr, 0) {
                    reply.ok();
                    return;
                }
            }
        }
        offset_counter += 1;

        // Add ".." entry
        if offset <= offset_counter {
            if let Some(ref stats) = parent_stats {
                let attr = fillattr(stats);
                if reply.add(parent_ino, offset_counter + 1, "..", &TTL, &attr, 0) {
                    reply.ok();
                    return;
                }
            }
        }
        offset_counter += 1;

        // Add directory entries with their attributes
        for entry in &entries {
            if offset <= offset_counter {
                let attr = fillattr(&entry.stats);
                self.events.remember(ino, entry.name.as_ref(), attr.ino);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);

                if reply.add(
                    entry.stats.ino as u64,
                    offset_counter + 1,
                    &entry.name,
                    &TTL,
                    &attr,
                    0,
                ) {
                    reply.ok();
                    return;
                }
            }
            offset_counter += 1;
        }

        reply.ok();
    }

    /// Creates a special file node (FIFO, device, socket, or regular file).
    ///
    /// Creates a file node at `name` under `parent` with the specified mode
    /// and device number, then stats it to return proper attributes.
    fn mknod(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let event = self.events.entry(req.pid(), "MKNOD", parent, name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!(
            "FUSE::mknod: parent={}, name={:?}, mode={:o}, rdev={}",
            parent,
            name,
            mode,
            rdev
        );

        let Some(name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let uid = req.uid();
        let gid = req.gid();
        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self.runtime.block_on(async move {
            fs.mknod(parent as i64, &name_owned, mode, rdev as u64, uid, gid)
                .await
        });

        match result {
            Ok(stats) => {
                let attr = fillattr(&stats);
                self.events.finish(event, Some(attr.ino), None, 0);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Creates a new directory.
    ///
    /// Creates a directory at `name` under `parent`, then stats it to return
    /// proper attributes and cache the inode mapping.
    fn mkdir(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let event = self.events.entry(req.pid(), "MKDIR", parent, name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!(
            "FUSE::mkdir: parent={}, name={:?}, mode={:o}",
            parent,
            name,
            mode
        );

        let Some(name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let uid = req.uid();
        let gid = req.gid();
        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self
            .runtime
            .block_on(async move { fs.mkdir(parent as i64, &name_owned, mode, uid, gid).await });

        match result {
            Ok(stats) => {
                let attr = fillattr(&stats);
                self.events.finish(event, Some(attr.ino), None, 0);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Removes an empty directory.
    ///
    /// Verifies the target is a directory and is empty before removal.
    /// Returns `ENOTDIR` if not a directory, `ENOTEMPTY` if not empty.
    fn rmdir(&mut self, req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let event = self.events.entry(req.pid(), "RMDIR", parent, name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!("FUSE::rmdir: parent={}, name={:?}", parent, name);

        let Some(name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self
            .runtime
            .block_on(async move { fs.rmdir(parent as i64, &name_owned).await });

        match result {
            Ok(()) => {
                self.events.finish(event, None, None, 0);
                reply.ok();
                req.deferred_notifier().inval_entry(parent, name);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    // ─────────────────────────────────────────────────────────────
    // File Creation & Removal
    // ─────────────────────────────────────────────────────────────

    /// Creates and opens a new file.
    ///
    /// Creates an empty file at `name` under `parent`, allocates a file handle,
    /// and returns both the file attributes and handle for immediate use.
    fn create(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let event = self.events.entry(req.pid(), "CREATE", parent, name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!(
            "FUSE::create: parent={}, name={:?}, mode={:o}",
            parent,
            name,
            mode
        );

        let Some(name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        // Create file with mode, get stats and file handle in one operation
        let uid = req.uid();
        let gid = req.gid();
        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self.runtime.block_on(async move {
            fs.create_file(parent as i64, &name_owned, mode, uid, gid)
                .await
        });

        match result {
            Ok((stats, file)) => {
                let attr = fillattr(&stats);

                let fh = self.alloc_fh();
                file.pin();
                self.events.finish(event, Some(attr.ino), Some(fh), 0);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                let tracked = self.events.opened(req.pid(), attr.ino, fh, flags);
                self.open_files
                    .lock()
                    .insert(fh, OpenFile { file, tracked });
                reply.created(&TTL, &attr, 0, fh, self.open_flags(flags));
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Creates a symbolic link.
    ///
    /// Creates a symlink at `name` under `parent` pointing to `link`.
    fn symlink(
        &mut self,
        req: &Request,
        parent: u64,
        link_name: &OsStr,
        target: &std::path::Path,
        reply: ReplyEntry,
    ) {
        let event = self
            .events
            .entry(req.pid(), "SYMLINK", parent, link_name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!(
            "FUSE::symlink: parent={}, link_name={:?}, target={:?}",
            parent,
            link_name,
            target
        );

        let Some(name_str) = link_name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let Some(target_str) = target.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let uid = req.uid();
        let gid = req.gid();
        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let target_owned = target_str.to_string();
        let result = self.runtime.block_on(async move {
            fs.symlink(parent as i64, &name_owned, &target_owned, uid, gid)
                .await
        });

        match result {
            Ok(stats) => {
                let attr = fillattr(&stats);
                self.events.finish(event, Some(attr.ino), None, 0);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Creates a hard link.
    ///
    /// Creates a new directory entry `newname` under `newparent` that refers to the
    /// same inode as `ino`. The link count of the inode is incremented.
    fn link(
        &mut self,
        req: &Request,
        ino: u64,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let event = self
            .events
            .entry(req.pid(), "LINK", newparent, newname, None);
        let _permit = authorize!(self.events.allow_entry(&event, Some(ino)), reply);
        tracing::debug!(
            "FUSE::link: ino={}, newparent={}, newname={:?}",
            ino,
            newparent,
            newname
        );

        let Some(name_str) = newname.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self
            .runtime
            .block_on(async move { fs.link(ino as i64, newparent as i64, &name_owned).await });

        match result {
            Ok(stats) => {
                let attr = fillattr(&stats);
                self.events.finish(event, Some(attr.ino), None, 0);
                self.events
                    .note_links(attr.ino, attr.nlink, attr.kind == FileType::Directory);
                reply.entry(&TTL, &attr, 0);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Removes a file (unlinks it from the directory).
    ///
    /// Gets the file's inode before removal to clean up the path cache.
    fn unlink(&mut self, req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let event = self.events.entry(req.pid(), "UNLINK", parent, name, None);
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!("FUSE::unlink: parent={}, name={:?}", parent, name);

        let Some(name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let fs = self.fs.clone();
        let name_owned = name_str.to_string();
        let result = self
            .runtime
            .block_on(async move { fs.unlink(parent as i64, &name_owned).await });

        match result {
            Ok(()) => {
                self.events.finish(event, None, None, 0);
                reply.ok();
                req.deferred_notifier().inval_entry(parent, name);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    /// Renames a file or directory.
    ///
    /// Moves `name` from `parent` to `newname` under `newparent`.
    fn rename(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let event = self.events.entry(
            req.pid(),
            "RENAME",
            parent,
            name,
            Some((newparent, newname)),
        );
        let _permit = authorize!(self.events.allow_entry(&event, None), reply);
        tracing::debug!(
            "FUSE::rename: parent={}, name={:?}, newparent={}, newname={:?}",
            parent,
            name,
            newparent,
            newname
        );

        let Some(old_name_str) = name.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let Some(new_name_str) = newname.to_str() else {
            self.events.finish(event, None, None, libc::EINVAL);
            reply.error(libc::EINVAL);
            return;
        };

        let fs = self.fs.clone();
        let old_name_owned = old_name_str.to_string();
        let new_name_owned = new_name_str.to_string();
        let result = self.runtime.block_on(async move {
            fs.rename(
                parent as i64,
                &old_name_owned,
                newparent as i64,
                &new_name_owned,
            )
            .await
        });

        match result {
            Ok(()) => {
                self.events.finish(event, None, None, 0);
                reply.ok();
                let dn = req.deferred_notifier();
                dn.inval_entry(parent, name);
                dn.inval_entry(newparent, newname);
            }
            Err(e) => {
                self.events.finish(event, None, None, error_to_errno(&e));
                reply.error(error_to_errno(&e));
            }
        }
    }

    // ─────────────────────────────────────────────────────────────
    // File I/O Lifecycle
    // ─────────────────────────────────────────────────────────────

    /// Opens a file for reading or writing.
    ///
    /// Allocates a file handle and opens the file in the filesystem layer.
    fn open(&mut self, req: &Request, ino: u64, flags: i32, reply: ReplyOpen) {
        let _permit = if flags & (libc::O_ACCMODE | libc::O_TRUNC) != 0 {
            authorize!(self.events.allow_inode(req.pid(), ino, "OPEN_WRITE"), reply)
        } else {
            None
        };
        tracing::debug!("FUSE::open: ino={}, flags={}", ino, flags);

        let fs = self.fs.clone();
        let result = self
            .runtime
            .block_on(async move { fs.open(ino as i64, flags).await });

        match result {
            Ok(file) => {
                let fh = self.alloc_fh();
                file.pin();
                let tracked = self.events.opened(req.pid(), ino, fh, flags);
                self.open_files
                    .lock()
                    .insert(fh, OpenFile { file, tracked });
                reply.opened(fh, self.open_flags(flags));
            }
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Reads data using the file handle.
    fn read(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        tracing::debug!("FUSE::read: fh={}, offset={}, size={}", fh, offset, size);
        let file = {
            let open_files = self.open_files.lock();
            let Some(open_file) = open_files.get(&fh) else {
                reply.error(libc::EBADF);
                return;
            };
            open_file.file.clone()
        };

        let result = self
            .runtime
            .block_on(async move { file.pread(offset as u64, size as u64).await });

        match result {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Writes data using the file handle.
    fn write(
        &mut self,
        req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let event = self
            .events
            .write(req.pid(), ino, fh, offset, data.len(), write_flags);
        let permit = authorize!(self.events.allow_write(&event), reply);
        tracing::debug!(
            "FUSE::write: fh={}, offset={}, data_len={}",
            fh,
            offset,
            data.len()
        );
        let file = {
            let open_files = self.open_files.lock();
            let Some(open_file) = open_files.get(&fh) else {
                drop(open_files);
                self.drain_writes();
                self.events.finish_write(event, libc::EBADF);
                reply.error(libc::EBADF);
                return;
            };
            open_file.file.clone()
        };

        if self.batch
            && data.len() <= MAX_BATCH_WRITE
            && offset >= 0
            && self.writers.observe(req.pid())
            && file.as_agentfs_file().is_some()
        {
            // The kernel reuses the receive buffer on the next request.
            // Recycle at most MAX_BATCH bounded payload buffers per mount.
            let mut owned = std::mem::take(&mut self.buffers[self.pending.len()]);
            owned.clear();
            owned.extend_from_slice(data);
            if self.pending.is_empty() {
                self.deadline = Some(std::time::Instant::now() + BATCH_GRACE);
            }
            self.pending.push(PendingWrite {
                _permit: permit,
                file,
                offset: offset as u64,
                data: owned,
                event,
                reply,
            });
            if self.pending.len() == MAX_BATCH {
                self.drain_writes();
            }
            return;
        }
        self.drain_writes();
        if let Some(counts) = &mut self.counts {
            counts[1] += 1;
        }
        let data_len = data.len();
        let result = self.runtime.block_on(file.pwrite(offset as u64, data));
        self.events.finish_write(
            event,
            result.as_ref().err().map(error_to_errno).unwrap_or(0),
        );
        match result {
            Ok(()) => {
                reply.written(data_len as u32);
                if let Some(wal) = &mut self.wal {
                    if data_len > 0 && file.as_agentfs_file().is_some() {
                        wal.committed(SINGLE_WAL_INTERVAL);
                    }
                }
            }
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Flushes data to the backend storage.
    ///
    /// Since writes go directly to the database, this is a no-op.
    fn flush(&mut self, _req: &Request, _ino: u64, fh: u64, _lock_owner: u64, reply: ReplyEmpty) {
        tracing::debug!("FUSE::flush: fh={}", fh);
        let open_files = self.open_files.lock();
        if open_files.contains_key(&fh) {
            reply.ok();
        } else {
            reply.error(libc::EBADF);
        }
    }

    /// Synchronizes file data to persistent storage using the file handle.
    ///
    /// This now uses the file handle's fsync which knows which layer(s) the
    /// file exists in, avoiding errors when a file only exists in one layer.
    fn fsync(&mut self, _req: &Request, _ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        tracing::debug!("FUSE::fsync: fh={}", fh);
        let file = {
            let open_files = self.open_files.lock();
            match open_files.get(&fh) {
                Some(open_file) => open_file.file.clone(),
                None => {
                    reply.error(libc::EBADF);
                    return;
                }
            }
        };

        let result = self.runtime.block_on(async move { file.fsync().await });

        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(error_to_errno(&e)),
        }
    }

    /// Releases (closes) an open file handle.
    ///
    /// Removes the file handle from the open files table.
    /// Since writes go directly to the database, no flushing is needed.
    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        tracing::debug!("FUSE::release: fh={}", fh);
        let released = {
            let mut files = self.open_files.lock();
            let handle = files.remove(&fh);
            if files.is_empty() {
                self.writers = Writers::default();
            }
            handle
        };
        if let Some(handle) = released {
            self.events.released(_ino, fh, handle.tracked);
            if let Err(e) = self.runtime.block_on(handle.file.unpin()) {
                tracing::warn!("Could not release backing inode: {e}");
                reply.error(error_to_errno(&e));
                return;
            }
        }
        reply.ok();
    }

    /// Returns filesystem statistics.
    ///
    /// Queries actual usage from the SDK and reports it to tools like `df`.
    fn statfs(&mut self, _req: &Request, _ino: u64, reply: ReplyStatfs) {
        tracing::debug!("FUSE::statfs");
        const BLOCK_SIZE: u64 = 4096;
        const TOTAL_INODES: u64 = 1_000_000; // Virtual limit
        const MAX_NAMELEN: u32 = 255;

        let fs = self.fs.clone();
        let result = self.runtime.block_on(async move { fs.statfs().await });

        let (used_blocks, used_inodes) = match result {
            Ok(stats) => {
                let used_blocks = stats.bytes_used.div_ceil(BLOCK_SIZE);
                (used_blocks, stats.inodes)
            }
            Err(_) => (0, 1), // Fallback: just root inode
        };

        // Report a large virtual capacity so tools don't think we're out of space
        const TOTAL_BLOCKS: u64 = 1024 * 1024 * 1024; // ~4TB virtual size
        let free_blocks = TOTAL_BLOCKS.saturating_sub(used_blocks);
        let free_inodes = TOTAL_INODES.saturating_sub(used_inodes);

        reply.statfs(
            TOTAL_BLOCKS,
            free_blocks,
            free_blocks,
            TOTAL_INODES,
            free_inodes,
            BLOCK_SIZE as u32,
            MAX_NAMELEN,       // namelen: maximum filename length
            BLOCK_SIZE as u32, // frsize: fragment size
        );
    }

    // ─────────────────────────────────────────────────────────────
    // Inode Lifecycle
    // ─────────────────────────────────────────────────────────────

    /// Forget about an inode.
    ///
    /// Called when the kernel removes an inode from its cache. For passthrough
    /// filesystems (like HostFS), this allows releasing O_PATH file descriptors
    /// that were cached for the inode, preventing file descriptor exhaustion.
    fn forget(&mut self, _req: &Request, ino: u64, nlookup: u64) {
        self.events.forget(ino);
        tracing::debug!("FUSE::forget: ino={}, nlookup={}", ino, nlookup);
        let fs = self.fs.clone();
        self.runtime.block_on(async move {
            fs.forget(ino as i64, nlookup).await;
        });
    }

    /// Batch forget multiple inodes at once.
    ///
    /// This is an optimization over calling forget() individually for each inode.
    fn batch_forget(&mut self, _req: &Request, nodes: &[fuse_forget_one]) {
        for node in nodes {
            self.events.forget(node.nodeid);
        }
        tracing::debug!("FUSE::batch_forget: {} nodes", nodes.len());
        let fs = self.fs.clone();
        let nodes_vec: Vec<(i64, u64)> =
            nodes.iter().map(|n| (n.nodeid as i64, n.nlookup)).collect();
        self.runtime.block_on(async move {
            for (ino, nlookup) in nodes_vec {
                fs.forget(ino, nlookup).await;
            }
        });
    }
}

impl AgentFSFuse {
    /// Create a new FUSE filesystem adapter wrapping a FileSystem instance.
    ///
    /// The provided Tokio runtime is used to execute async FileSystem operations
    /// from within synchronous FUSE callbacks via `block_on`.
    fn new(fs: Arc<dyn FileSystem>, runtime: Runtime) -> Self {
        Self {
            fs,
            runtime,
            open_files: Arc::new(Mutex::new(HashMap::new())),
            next_fh: AtomicU64::new(1),
            events: Default::default(),
            batch: false,
            wal: None,
            pending: Vec::with_capacity(MAX_BATCH),
            deadline: None,
            buffers: Default::default(),
            writers: Writers::default(),
            counts: None,
        }
    }

    // Prevent delayed shared mmap writes from bypassing checks on live handles.
    fn open_flags(&self, flags: i32) -> u32 {
        if self.events.recorder.policy.is_some() && flags & libc::O_ACCMODE != 0 {
            crate::fuser::consts::FOPEN_DIRECT_IO
        } else {
            0
        }
    }

    /// Allocate a new file handle for tracking open files.
    ///
    /// Similar to the Linux kernel's `get_unused_fd()`, this returns a unique
    /// handle that identifies an open file throughout its lifetime.
    fn alloc_fh(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::SeqCst)
    }
}

// ─────────────────────────────────────────────────────────────
// Attribute Conversion
// ─────────────────────────────────────────────────────────────

/// Fill a `FileAttr` from AgentFS stats.
///
/// Similar to the Linux kernel's `generic_fillattr()`, this converts
/// filesystem-specific stat information into the VFS attribute structure.
///
/// The uid and gid parameters override the stored values to ensure proper
/// file ownership reporting (avoids "dubious ownership" errors from git).
fn fillattr(stats: &Stats) -> FileAttr {
    let file_type = stats.mode & S_IFMT;
    let kind = match file_type {
        S_IFDIR => FileType::Directory,
        S_IFLNK => FileType::Symlink,
        S_IFIFO => FileType::NamedPipe,
        S_IFCHR => FileType::CharDevice,
        S_IFBLK => FileType::BlockDevice,
        S_IFSOCK => FileType::Socket,
        _ => FileType::RegularFile,
    };

    let size = if file_type == S_IFDIR {
        4096_u64 // Standard directory size
    } else {
        stats.size as u64
    };

    FileAttr {
        ino: stats.ino as u64,
        size,
        blocks: size.div_ceil(512),
        atime: UNIX_EPOCH + Duration::new(stats.atime as u64, stats.atime_nsec),
        mtime: UNIX_EPOCH + Duration::new(stats.mtime as u64, stats.mtime_nsec),
        ctime: UNIX_EPOCH + Duration::new(stats.ctime as u64, stats.ctime_nsec),
        crtime: UNIX_EPOCH,
        kind,
        perm: (stats.mode & 0o7777) as u16,
        nlink: stats.nlink,
        uid: stats.uid,
        gid: stats.gid,
        rdev: stats.rdev as u32,
        flags: 0,
        blksize: 512,
    }
}

/// Check if allow_other is supported for FUSE mounts.
///
/// Returns true if the current user is root or if user_allow_other is enabled
/// in /etc/fuse.conf.
fn allow_other_supported() -> bool {
    // Root can always use allow_other
    if unsafe { libc::getuid() } == 0 {
        return true;
    }

    // Check if user_allow_other is enabled in /etc/fuse.conf
    if let Ok(contents) = std::fs::read_to_string("/etc/fuse.conf") {
        for line in contents.lines() {
            let line = line.trim();
            // Skip comments and empty lines
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if line == "user_allow_other" {
                return true;
            }
        }
    }

    false
}

pub fn mount(
    fs: Arc<dyn FileSystem>,
    opts: FuseMountOptions,
    runtime: Runtime,
) -> anyhow::Result<()> {
    session(fs, opts, runtime, Default::default(), None)?.run()?;
    Ok(())
}

pub(crate) fn session(
    fs: Arc<dyn FileSystem>,
    opts: FuseMountOptions,
    runtime: Runtime,
    recorder: crate::cmd::workspace::events::Recorder,
    wal: Option<WalHint>,
) -> anyhow::Result<crate::fuser::Session<impl crate::fuser::Filesystem + Send>> {
    // Raise fd limit to hard limit to prevent "too many open files" errors
    // when passthrough filesystems cache O_PATH file descriptors
    maximize_fd_limit();

    let mut fs = AgentFSFuse::new(fs, runtime);
    fs.wal = wal;
    fs.batch = recorder.enabled()
        && recorder.mode == crate::cmd::workspace::EventMode::Precise
        && std::env::var("AGENTFS_WRITE_BATCH").as_deref() != Ok("0");
    if std::env::var("AGENTFS_WRITE_BATCH_STATS").as_deref() == Ok("1") {
        fs.counts = Some([0; MAX_BATCH + 1]);
    }
    fs.events.recorder = recorder;

    let mut mount_opts = vec![
        MountOption::FSName(opts.fsname),
        // Enable kernel-level permission checking based on file mode/uid/gid
        MountOption::DefaultPermissions,
    ];

    // Allow users other than the one who mounted the filesystem to access it.
    // This requires either running as root or having user_allow_other enabled
    // in /etc/fuse.conf.
    if opts.allow_other {
        if allow_other_supported() {
            mount_opts.push(MountOption::AllowOther);
        } else {
            anyhow::bail!(
                "FUSE allow_other not supported. Add 'user_allow_other' to /etc/fuse.conf or run as root."
            );
        }
    }

    if opts.auto_unmount {
        mount_opts.push(MountOption::AutoUnmount);
    }
    if opts.allow_root {
        mount_opts.push(MountOption::AllowRoot);
    }

    crate::fuser::check_option_conflicts(&mount_opts)?;
    Ok(crate::fuser::Session::new(
        fs,
        &opts.mountpoint,
        &mount_opts,
    )?)
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn wal_hint_skips_missing_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("test-wal");
        assert!(WalHint::from_wal(wal.to_str().unwrap()).is_none());
        assert!(WalHint::from_wal(dir.path().to_str().unwrap()).is_none());
        let target = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::os::unix::fs::symlink(target.path(), &wal).unwrap();
        assert!(WalHint::from_wal(wal.to_str().unwrap()).is_none());
    }

    #[test]
    fn wal_worker_failure_preserves_descriptor() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let weak = Arc::downgrade(&file);
        let mut hint = WalHint::attach(file, tx, Err(std::io::ErrorKind::WouldBlock.into()));
        assert!(hint.tx.is_none());
        hint.committed(BATCH_WAL_INTERVAL);
        assert_eq!(hint.count, 0);
        assert!(hint.stop().disabled);
        assert!(weak.upgrade().is_some());
        drop(hint);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn wal_cadence_preserves_progress_across_mode_changes() {
        let (sent, received) = std::sync::mpsc::channel();
        let mut hint = WalHint::start(tempfile::tempfile().unwrap(), move |_| {
            sent.send(()).is_ok()
        });
        for _ in 1..SINGLE_WAL_INTERVAL {
            hint.committed(SINGLE_WAL_INTERVAL);
        }
        assert_eq!(hint.count, SINGLE_WAL_INTERVAL - 1);
        hint.committed(BATCH_WAL_INTERVAL);
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(hint.count, 0);
        for _ in 1..BATCH_WAL_INTERVAL {
            hint.committed(BATCH_WAL_INTERVAL);
        }
        for _ in BATCH_WAL_INTERVAL..SINGLE_WAL_INTERVAL {
            hint.committed(SINGLE_WAL_INTERVAL);
        }
        assert_eq!(hint.count, SINGLE_WAL_INTERVAL - 1);
        hint.committed(SINGLE_WAL_INTERVAL);
        assert_eq!(hint.stop().submitted, 2);
    }

    #[test]
    fn wal_worker_stops_at_first_error() {
        let mut hint = WalHint::start(tempfile::tempfile().unwrap(), |_| false);
        for _ in 1..BATCH_WAL_INTERVAL {
            hint.committed(BATCH_WAL_INTERVAL);
        }
        assert_eq!(hint.count, BATCH_WAL_INTERVAL - 1);
        hint.committed(BATCH_WAL_INTERVAL);
        assert_eq!(
            hint.stop(),
            WalStats {
                submitted: 0,
                disabled: true
            }
        );
        assert!(hint.tx.is_none());
        assert!(hint.worker.is_none());
    }

    #[test]
    fn slow_wal_worker_coalesces_and_drains_on_shutdown() {
        use std::sync::mpsc::channel;
        let (started, ready) = channel();
        let (release, blocked) = channel();
        let mut first = true;
        let mut hint = WalHint::start(tempfile::tempfile().unwrap(), move |_| {
            if first {
                first = false;
                started.send(std::thread::current().id()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            true
        });
        for _ in 0..BATCH_WAL_INTERVAL {
            hint.committed(BATCH_WAL_INTERVAL);
        }
        assert_ne!(
            ready.recv_timeout(Duration::from_secs(5)).unwrap(),
            std::thread::current().id()
        );
        for _ in 0..BATCH_WAL_INTERVAL * 10 {
            hint.committed(BATCH_WAL_INTERVAL);
        }
        assert_eq!(hint.merged, 9);
        release.send(()).unwrap();
        assert_eq!(
            hint.stop(),
            WalStats {
                submitted: 2,
                disabled: false
            }
        );
    }

    #[test]
    fn retry_only_for_missing_peers_in_small_batches() {
        let mut writers = Writers::default();
        writers.observe(11);
        assert!(!writers.awaiting_peers(1));
        writers.observe(12);
        assert!(!writers.awaiting_peers(0));
        assert!(writers.awaiting_peers(1));
        assert!(!writers.awaiting_peers(2));
        writers.observe(13);
        assert!(writers.awaiting_peers(2));
        assert!(!writers.awaiting_peers(3));
        writers.observe(14);
        writers.observe(15);
        assert!(writers.awaiting_peers(3));
        assert!(!writers.awaiting_peers(4));
        for _ in 0..MAX_BATCH {
            writers.observe(15);
        }
        assert!(!writers.awaiting_peers(1));
    }

    #[test]
    fn only_mixed_writer_threads_enable_batching() {
        let mut writers = Writers::default();
        for _ in 0..1000 {
            assert!(!writers.observe(1));
        }
        assert!(writers.observe(2));
        for _ in 1..MAX_BATCH {
            assert!(writers.observe(2));
        }
        assert!(!writers.observe(2));
        for i in 0..100 {
            assert!(writers.observe(i % 2 + 1));
        }
    }
}
