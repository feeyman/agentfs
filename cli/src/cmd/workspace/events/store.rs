use super::*;
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::SystemTime,
};

const SEGMENT: u64 = 16 * 1024 * 1024;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 86400);

pub(super) fn root() -> Result<PathBuf> {
    Ok(dirs::state_dir()
        .context("No XDG state directory")?
        .join("agentfs/events"))
}

// Include creation time so a recycled dev/inode cannot inherit an old history.
pub(crate) fn workspace(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let meta = path.metadata()?;
    let born = meta
        .created()
        .context("DB birth time unavailable")?
        .duration_since(SystemTime::UNIX_EPOCH)?;
    let digest = Sha256::digest(format!("{}:{}:{}", meta.dev(), meta.ino(), born.as_nanos()));
    Ok(format!("{digest:x}"))
}

fn private(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let m = dir.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0,
        "Unsafe event directory {}",
        dir.display()
    );
    Ok(())
}

fn publish(dir: &Path, name: &str, value: &Value) -> Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    let mut file = create(&tmp)?;
    serde_json::to_writer(&mut file, value)?;
    file.sync_data()?;
    fs::rename(tmp, dir.join(name))?;
    Ok(())
}

fn create(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn prune(dir: &Path, current: &Path) -> Result<()> {
    let mut segments = vec![];
    for d in fs::read_dir(dir)? {
        let d = d?;
        if !d.file_type()?.is_dir() {
            continue;
        }
        for f in fs::read_dir(d.path())? {
            let f = f?;
            if f.path() != current
                && f.path().extension().is_some_and(|e| e == "jsonl")
                && f.file_type()?.is_file()
            {
                let meta = f.metadata()?;
                segments.push((meta.modified()?, f.path(), meta.len()));
            }
        }
    }
    segments.sort();
    let mut bytes = SEGMENT;
    for (time, path, len) in segments.into_iter().rev() {
        bytes += len;
        if bytes > MAX_BYTES || time.elapsed().unwrap_or_default() > RETENTION {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

enum Record {
    Other(Value),
    Write(WriteEvent, i32),
}

type Queued = (u64, chrono::DateTime<chrono::Utc>, Record);

pub(crate) struct Journal {
    tx: Option<mpsc::SyncSender<Queued>>,
    next: Mutex<u64>,
    done: Mutex<mpsc::Receiver<u64>>,
    failed: Arc<AtomicBool>,
    lost: AtomicU64,
    dir: PathBuf,
}

impl Journal {
    pub(super) fn start(
        path: &str,
        base: &str,
        mount: &Path,
        session: &str,
        config: EventConfig,
    ) -> Result<Self> {
        let root = root()?;
        let base = fs::canonicalize(base)?;
        // Resolve existing ancestors before creating any directory.
        let parent = root
            .ancestors()
            .find(|p| p.exists())
            .context("No state parent")?;
        let resolved = parent.canonicalize()?.join(root.strip_prefix(parent)?);
        ensure!(
            !resolved.starts_with(&base) && !resolved.starts_with(mount),
            "Events must be outside BASE and the mount"
        );
        private(&root)?;
        let db = Path::new(path).canonicalize()?;
        let id = workspace(&db)?;
        let work = root.join(&id);
        private(&work)?;
        let dir = work.join(session);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let initial = dir.join("00000000000000000001.jsonl");
        let file = create(&initial)?;
        prune(&work, &initial)?;
        let mut meta = json!({"version":1,"workspace_id":id,"session_id":session,"db":db,"base":base,"event_mode":config.mode,"started_at":now()});
        if config.writable_handles {
            meta["writable_handles"] = json!(true);
            meta["conflicts"] = json!(if config.enforce { "enforce" } else { "warn" });
        }
        publish(&dir, "session.json", &meta)?;
        let (tx, rx) = mpsc::sync_channel::<Queued>(8192);
        let (finish, done) = mpsc::channel();
        let failed = Arc::new(AtomicBool::new(false));
        let lost = AtomicU64::new(0);
        let mut sink = Sink {
            file,
            work,
            dir: dir.clone(),
            bytes: 0,
            buffer: Vec::with_capacity(768),
            id,
            session: session.into(),
        };
        let error = failed.clone();
        std::thread::Builder::new()
            .name("agentfs-events".into())
            .spawn(move || {
                let mut last = 0;
                for (seq, time, record) in rx {
                    let time = time.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                    let result = match record {
                        Record::Other(mut row) => {
                            row["time"] = Value::String(time);
                            sink.append(seq, row)
                        }
                        Record::Write(event, errno) => sink.append_write(seq, &time, event, errno),
                    };
                    if let Err(e) = result {
                        error.store(true, Ordering::Release);
                        eprintln!("Event writer failed: {e:#}");
                        return;
                    }
                    last = seq;
                }
                if sink.file.sync_data().is_ok() {
                    let _ = finish.send(last);
                }
            })?;
        let journal = Self {
            tx: Some(tx),
            next: Mutex::new(0),
            done: Mutex::new(done),
            failed,
            lost,
            dir,
        };
        journal.push(json!({"kind":"session","op":"START"}));
        Ok(journal)
    }

    pub(super) fn push(&self, row: Value) {
        let oversized = ["path", "new_path"]
            .iter()
            .any(|k| row[*k].as_str().is_some_and(|s| s.len() > 8192));
        self.enqueue(Record::Other(row), oversized);
    }

    pub(super) fn push_write(&self, event: WriteEvent, errno: i32) {
        let oversized = event.path.as_ref().is_ok_and(|s| s.len() > 8192);
        self.enqueue(Record::Write(event, errno), oversized);
    }

    fn enqueue(&self, record: Record, oversized: bool) {
        let mut seq = self.next.lock();
        *seq += 1;
        if oversized
            || self
                .tx
                .as_ref()
                .unwrap()
                .try_send((*seq, chrono::Utc::now(), record))
                .is_err()
        {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let count = *self.next.lock();
        drop(self.tx.take());
        if let Ok(last) = self.done.lock().recv_timeout(Duration::from_secs(5)) {
            let end = json!({"last_seq":count,"persisted":last,"ended_at":now(),"lost":self.lost.load(Ordering::Relaxed)});
            if let Err(e) = publish(&self.dir, "end.json", &end) {
                eprintln!("Could not finalize event log: {e:#}");
            }
        }
    }
}

struct Sink {
    file: fs::File,
    work: PathBuf,
    dir: PathBuf,
    bytes: u64,
    buffer: Vec<u8>,
    id: String,
    session: String,
}
impl Sink {
    fn append(&mut self, seq: u64, mut row: Value) -> Result<()> {
        row["version"] = json!(1);
        row["seq"] = json!(seq);
        row["session_id"] = json!(self.session);
        row["workspace_id"] = json!(self.id);
        self.buffer.clear();
        serde_json::to_writer(&mut self.buffer, &row)?;
        self.flush_line(seq)
    }

    // Serialize a WRITE directly into a reusable buffer without constructing
    // a JSON tree or copying path, member and workspace strings per request.
    fn append_write(&mut self, seq: u64, time: &str, event: WriteEvent, errno: i32) -> Result<()> {
        #[derive(serde::Serialize)]
        struct WriteRow<'a> {
            version: u8,
            seq: u64,
            time: &'a str,
            session_id: &'a str,
            workspace_id: &'a str,
            #[serde(flatten)]
            actor: Actor,
            kind: &'static str,
            op: &'static str,
            path_status: &'static str,
            path: Option<String>,
            fh: u64,
            inode: u64,
            object_id: &'a str,
            offset: i64,
            write_flags: u32,
            requested_bytes: usize,
            written_bytes: usize,
            result: &'static str,
            errno: i32,
        }
        let row = WriteRow {
            version: 1,
            seq,
            time,
            session_id: &self.session,
            workspace_id: &self.id,
            actor: event.actor,
            kind: "file",
            op: "WRITE",
            path_status: event.path.as_ref().err().copied().unwrap_or("known"),
            path: event.path.ok(),
            fh: event.fh,
            inode: event.inode,
            object_id: &event.object_id,
            offset: event.offset,
            write_flags: event.flags,
            requested_bytes: event.len,
            written_bytes: if errno == 0 { event.len } else { 0 },
            result: if errno == 0 { "ok" } else { "error" },
            errno,
        };
        self.buffer.clear();
        serde_json::to_writer(&mut self.buffer, &row)?;
        self.flush_line(seq)
    }

    fn flush_line(&mut self, seq: u64) -> Result<()> {
        self.buffer.push(b'\n');
        if self.bytes + self.buffer.len() as u64 > SEGMENT {
            self.file.sync_data()?;
            let next = self.dir.join(format!("{seq:020}.jsonl"));
            self.file = create(&next)?;
            prune(&self.work, &next)?;
            self.bytes = 0;
        }
        self.file.write_all(&self.buffer)?;
        self.bytes += self.buffer.len() as u64;
        Ok(())
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

impl Recorder {
    pub(crate) fn status(&self) -> Value {
        match &self.journal {
            Some(j) => json!({"version":1,"directory":j.dir,"lost":j.lost.load(Ordering::Relaxed),
                "failed":j.failed.load(Ordering::Acquire)}),
            None => json!({"version":1,"disabled":true}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn overflow_keeps_sequence_numbers_and_tail() {
        let tmp = tempdir().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let (finish, done) = mpsc::channel();
        let journal = Journal {
            tx: Some(tx),
            next: Mutex::new(0),
            done: Mutex::new(done),
            failed: Arc::new(AtomicBool::new(false)),
            lost: AtomicU64::new(0),
            dir: tmp.path().to_owned(),
        };
        journal.push(json!({}));
        journal.push(json!({}));
        assert_eq!(rx.recv().unwrap().0, 1);
        journal.push(json!({}));
        journal.push(json!({}));
        assert_eq!(rx.recv().unwrap().0, 3);
        finish.send(3).unwrap();
        drop(journal);
        let end: Value =
            serde_json::from_slice(&fs::read(tmp.path().join("end.json")).unwrap()).unwrap();
        assert_eq!(end["last_seq"], 4);
        assert_eq!(end["lost"], 2);
        assert_eq!(end["persisted"], 3);
    }

    #[test]
    fn rotate_and_expire_only_sealed_segments() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("session");
        private(&dir).unwrap();
        let first = dir.join("00000000000000000001.jsonl");
        let mut sink = Sink {
            file: create(&first).unwrap(),
            bytes: 0,
            buffer: Vec::with_capacity(768),
            dir: dir.clone(),
            work: tmp.path().to_owned(),
            id: "db".into(),
            session: "session".into(),
        };
        for seq in 1..=1000 {
            sink.append(seq, json!({"kind":"file"})).unwrap();
        }
        sink.bytes = SEGMENT;
        sink.append(1001, json!({"kind":"file"})).unwrap();
        let sealed = fs::read_to_string(&first).unwrap();
        assert_eq!(sealed.lines().count(), 1000);
        for (i, line) in sealed.lines().enumerate() {
            let row: Value = serde_json::from_str(line).unwrap();
            assert_eq!(row["seq"], i + 1);
        }
        let current = dir.join("00000000000000001001.jsonl");
        let past = filetime::FileTime::from_unix_time(1, 0);
        filetime::set_file_mtime(&first, past).unwrap();
        filetime::set_file_mtime(&current, past).unwrap();
        prune(tmp.path(), &current).unwrap();
        assert!(!first.exists());
        assert!(current.exists());
    }

    #[test]
    fn disk_full_returns_a_writer_error() {
        let tmp = tempdir().unwrap();
        let mut sink = Sink {
            file: fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
            bytes: 0,
            buffer: Vec::with_capacity(768),
            dir: tmp.path().into(),
            work: tmp.path().into(),
            id: "db".into(),
            session: "session".into(),
        };
        assert!(sink.append(1, json!({"kind":"file"})).is_err());
        assert_eq!(sink.bytes, 0);
    }
}
