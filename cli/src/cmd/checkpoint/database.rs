//! Only Turso opens the disposable copy. Never checkpoint a source in place.
use super::*;
use rustix::fs::{fcntl_lock, FlockOperation};
use std::io::{BufReader, Read};

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn locked(path: &Path) -> Result<File> {
    let f = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1,
        "Expected regular DB/WAL without hard links"
    );
    fcntl_lock(&f, FlockOperation::NonBlockingLockExclusive)
        .context("DB or WAL is busy. Close all clients before checkpointing")?;
    Ok(f)
}

fn stamp(file: &File) -> io::Result<(u64, i64, i64)> {
    let m = file.metadata()?;
    Ok((m.len(), m.ctime(), m.ctime_nsec()))
}

pub(super) struct Source {
    db_stamp: (u64, i64, i64),
    wal_stamp: Option<(u64, i64, i64)>,
    db: File,
    wal: Option<File>,
    path: PathBuf,
    _claim: workspace::Claim,
}

impl Source {
    pub fn acquire(path: &Path, id: &str) -> Result<Self> {
        let claim = workspace::Claim::offline(path)?;
        let db = locked(path)?;
        let wal_path = sidecar(path, "-wal");
        let wal = if exists(&wal_path)? {
            Some(locked(&wal_path)?)
        } else {
            None
        };
        let source = Self {
            db_stamp: stamp(&db)?,
            wal_stamp: wal.as_ref().map(stamp).transpose()?,
            db,
            wal,
            path: path.to_owned(),
            _claim: claim,
        };
        source.check(id)?;
        Ok(source)
    }

    pub fn check(&self, id: &str) -> Result<()> {
        ensure!(
            events::workspace_id(&self.path)? == id,
            "DB identity changed"
        );
        ensure!(
            stamp(&self.db)? == self.db_stamp
                && self.wal.as_ref().map(stamp).transpose()? == self.wal_stamp,
            "Source changed during checkpoint"
        );
        let wal = sidecar(&self.path, "-wal");
        ensure!(exists(&wal)? == self.wal.is_some(), "WAL presence changed");
        for (path, file) in [(&self.path, Some(&self.db)), (&wal, self.wal.as_ref())] {
            if let Some(file) = file {
                let m = file.metadata()?;
                let named = path.symlink_metadata()?;
                ensure!(
                    m.nlink() == 1 && (m.dev(), m.ino()) == (named.dev(), named.ino()),
                    "DB or WAL replaced"
                );
            }
        }
        for suffix in ["-info", "-journal", "-shm", "-mvlog"] {
            ensure!(
                !exists(&sidecar(&self.path, suffix))?,
                "Unsupported DB sidecar {suffix}"
            );
        }
        Ok(())
    }

    pub async fn snapshot(&mut self, dest: &Path) -> Result<PathBuf> {
        let main = self.db_stamp.0;
        let wal = self.wal_stamp.map_or(0, |m| m.0);
        space(
            dest.parent().unwrap(),
            main.saturating_add(wal.saturating_mul(2)),
        )?;
        // POSIX record locks are process-wide. Never open another descriptor
        // for a locked inode, even for hashing, until the copy is complete.
        ensure!(
            io::copy(&mut self.db, &mut new_file(dest)?)? == main,
            "Short DB copy"
        );
        let mut magic = [0; 16];
        File::open(dest)?.read_exact(&mut magic)?;
        ensure!(
            &magic == b"SQLite format 3\0",
            "Expected an unencrypted local DB"
        );
        let log = sidecar(dest, "-wal");
        let frames = if wal > 0 {
            ensure!(
                io::copy(self.wal.as_mut().unwrap(), &mut new_file(&log)?)? == wal,
                "Short WAL copy"
            );
            active_frames(&log)?
        } else {
            0
        };
        let base = inspect(dest, Some(frames)).await?;
        if log.try_exists()? {
            ensure!(
                log.metadata()?.len() == 0,
                "WAL still contains data after TRUNCATE"
            );
            fs::remove_file(log)?;
        }
        Ok(base)
    }
}

// Turso restarts a fully backfilled WAL by incrementing salt_1 and
// checkpoint_seq. Older frames may remain beyond the current generation.
fn active_frames(path: &Path) -> Result<u64> {
    let mut reader = BufReader::new(File::open(path)?);
    let len = reader.get_ref().metadata()?.len();
    let mut h = [0; 32];
    reader.read_exact(&mut h).context("Short WAL header")?;
    let word = |b: &[u8]| u32::from_be_bytes(b[..4].try_into().unwrap());
    let size = word(&h[8..]);
    ensure!(
        matches!(word(&h), 0x377f0682 | 0x377f0683)
            && word(&h[4..]) == 3007000
            && size.is_power_of_two()
            && (512..=65536).contains(&size),
        "Invalid WAL header"
    );
    let frame_size = size as u64 + 24;
    ensure!((len - 32) % frame_size == 0, "Partial WAL frame");
    let mut frame = vec![0; frame_size as usize];
    let mut count = 0;
    let mut age = 0;
    for _ in 0..(len - 32) / frame_size {
        reader.read_exact(&mut frame)?;
        if frame[8..16] == h[16..24] {
            ensure!(age == 0, "Discontinuous WAL generation");
            count += 1;
        } else {
            let prior = word(&h[16..]).wrapping_sub(word(&frame[8..]));
            ensure!(
                prior > 0 && prior >= age && prior <= word(&h[12..]) && frame[12..16] != h[20..24],
                "Unrecognized WAL tail"
            );
            age = prior;
        }
    }
    ensure!(count > 0, "No current WAL frames");
    Ok(count)
}

// FULL reports the last committed frame after Turso validates the cumulative
// checksums. TRUNCATE alone reports zero even if a damaged tail was skipped.
pub(super) async fn inspect(path: &Path, frames: Option<u64>) -> Result<PathBuf> {
    let db = turso::Builder::new_local(path.to_str().context("Invalid DB path")?)
        .build()
        .await?;
    let conn = db.connect()?;
    if let Some(expected) = frames {
        for mode in ["FULL", "TRUNCATE"] {
            if mode == "TRUNCATE" {
                // Legacy readers reload mount-local HostFS inode numbers.
                // Discard only this cache on the scratch copy before sealing it.
                let mut origins = conn.query("SELECT 1 FROM fs_origin LIMIT 1", ()).await?;
                let has_origins = origins.next().await?.is_some();
                drop(origins);
                if has_origins {
                    conn.execute("DELETE FROM fs_origin", ()).await?;
                }
            }
            let mut rows = conn
                .query(&format!("PRAGMA wal_checkpoint({mode})"), ())
                .await?;
            let row = rows
                .next()
                .await?
                .context("Missing WAL checkpoint result")?;
            let log = row.get::<i64>(1)?;
            ensure!(
                row.get::<i64>(0)? == 0
                    && log >= 0
                    && log == row.get::<i64>(2)?
                    && (mode != "FULL" || log as u64 == expected)
                    && rows.next().await?.is_none(),
                "Incomplete WAL checkpoint or unaccounted WAL frames"
            );
        }
    }
    let mut rows = conn.query("PRAGMA integrity_check", ()).await?;
    ensure!(
        rows.next()
            .await?
            .context("No integrity result")?
            .get::<String>(0)?
            == "ok"
            && rows.next().await?.is_none(),
        "DB integrity check failed"
    );
    ensure!(
        agentfs_sdk::schema::detect_schema_version(&conn)
            .await?
            .is_some_and(|v| v.is_current()),
        "Unsupported AgentFS schema"
    );
    let mut rows = conn
        .query(
            "SELECT value FROM fs_overlay_config WHERE key='base_path'",
            (),
        )
        .await
        .context("Expected a local overlay database")?;
    let base = PathBuf::from(
        rows.next()
            .await?
            .context("Missing overlay BASE")?
            .get::<String>(0)?,
    );
    ensure!(base.is_absolute(), "Invalid overlay BASE");
    Ok(base)
}
