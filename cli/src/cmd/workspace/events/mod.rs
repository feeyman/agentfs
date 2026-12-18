//! Capture request identity before the operation. Only the writer touches log files.
pub mod policy;
mod query;
mod store;
use super::*;
use parking_lot::Mutex;
pub(crate) use query::{checkpoint_position, PathAgents};
pub use query::{conflicts, events, ConflictArgs, EventArgs};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::FileExt,
    },
    sync::Arc,
};
pub(crate) use store::workspace as workspace_id;
pub(crate) use store::Journal;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Recorder {
    journal: Option<Arc<Journal>>,
    pub(crate) mode: EventMode,
    writable_handles: bool,
    pub(crate) policy: Option<Arc<policy::Policy>>,
    pub(crate) warning: Option<String>,
    members: Arc<Mutex<HashMap<u32, Arc<RegisteredMember>>>>,
    // Bounded hints only. A cached number is never evidence of membership.
    workers: Arc<Mutex<HashMap<u32, u32>>>,
}

struct RegisteredMember {
    member: Member,
    ticks: u64,
    life: MemberLife,
}

enum MemberLife {
    PidFd(OwnedFd),
    Stat(fs::File),
}

impl MemberLife {
    fn open(pid: u32, stat: fs::File) -> Self {
        // pidfd_open pins process identity across PID reuse. Keep /proc fallback
        // for older kernels or containers that block pidfd_open.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd >= 0 {
            // SAFETY: pidfd_open returned a newly owned descriptor.
            Self::PidFd(unsafe { OwnedFd::from_raw_fd(fd as i32) })
        } else {
            Self::Stat(stat)
        }
    }

    fn alive(&self) -> Result<bool> {
        match self {
            Self::PidFd(fd) => {
                let mut descriptor = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                loop {
                    let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
                    if result >= 0 {
                        return Ok(result == 0);
                    }
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error.into());
                    }
                }
            }
            Self::Stat(stat) => {
                let mut buf = [0; 4096];
                let n = stat.read_at(&mut buf, 0)?;
                parse_stat(&buf[..n]).map(|_| true)
            }
        }
    }
}

impl Recorder {
    pub(crate) fn enabled(&self) -> bool {
        self.journal.is_some()
    }

    pub(crate) fn start(
        path: &str,
        base: &str,
        mount: &Path,
        session: &str,
        config: EventConfig,
    ) -> Self {
        match Journal::start(path, base, mount, session, config) {
            Ok(log) => Self {
                journal: Some(Arc::new(log)),
                mode: config.mode,
                writable_handles: config.writable_handles,
                policy: config.enforce.then(Default::default),
                ..Self::default()
            },
            Err(e) => {
                eprintln!("Warning: event recording unavailable: {e:#}");
                Self {
                    warning: Some(format!("{e:#}")),
                    ..Self::default()
                }
            }
        }
    }

    pub(super) fn online(&self, member: &Member) -> bool {
        let Ok(stat) = fs::File::open(format!("/proc/{}/stat", member.pid)) else {
            return false;
        };
        let Ok((before_parent, before_ticks)) = process_stat(&stat) else {
            return false;
        };
        let life = MemberLife::open(member.pid, stat);
        let (parent, ticks) = match &life {
            MemberLife::Stat(stat) => match process_stat(stat) {
                Ok(identity) => identity,
                Err(_) => return false,
            },
            MemberLife::PidFd(_) => {
                let Ok(stat) = fs::File::open(format!("/proc/{}/stat", member.pid)) else {
                    return false;
                };
                match process_stat(&stat) {
                    Ok(identity) => identity,
                    Err(_) => return false,
                }
            }
        };
        if (parent, ticks) != (before_parent, before_ticks) || parent != member.launcher_pid {
            return false;
        }
        if !self.enabled() {
            return true;
        }
        let registered = Arc::new(RegisteredMember {
            member: member.clone(),
            ticks,
            life,
        });
        if !registered.life.alive().unwrap_or(false) {
            return false;
        }
        self.members.lock().insert(member.pid, registered);
        self.log(json!({"kind":"member","op":"JOIN","member":member,"start_ticks":ticks}));
        true
    }

    pub(super) fn offline(&self, member: &Member) {
        let mut members = self.members.lock();
        if members
            .get(&member.pid)
            .is_some_and(|m| m.member.agent_id == member.agent_id)
        {
            members.remove(&member.pid);
            self.log(json!({"kind":"member","op":"LEAVE","agent_id":member.agent_id,"name":member.name,"pid":member.pid}));
        }
    }

    fn log(&self, row: Value) {
        if let Some(journal) = &self.journal {
            journal.push(row);
        }
    }

    fn identify(&self, tid: u32, cached: bool) -> Actor {
        let unknown = |reason| Actor::Unknown(tid, reason);
        if cached {
            return unknown("writeback");
        }
        if let Some(member) = self.registered(tid) {
            return self.identify_member(tid, tid, 0, member);
        }
        // tgkill with signal zero verifies that the *current* TID belongs
        // to this thread group without delivering a signal. Check the
        // registered leader's lifetime separately, including after PID reuse.
        let hint = self.workers.lock().get(&tid).copied();
        if let Some(pid) = hint {
            if let Some(member) = self.registered(pid) {
                // SAFETY: positive kernel ids and signal 0, no pointers.
                if unsafe {
                    libc::syscall(
                        libc::SYS_tgkill,
                        pid as libc::pid_t,
                        tid as libc::pid_t,
                        0 as libc::c_int,
                    )
                } == 0
                {
                    return self.identify_member(tid, pid, 0, member);
                }
            }
            self.workers.lock().remove(&tid);
        }
        let Some(mut pid) = tgid(tid) else {
            return unknown("unavailable");
        };
        for depth in 0..64 {
            if let Some(member) = self.registered(pid) {
                if depth == 0 && tid != pid {
                    let mut workers = self.workers.lock();
                    if workers.len() >= 256 {
                        workers.clear();
                    }
                    workers.insert(tid, pid);
                }
                return self.identify_member(tid, pid, depth, member);
            }
            let Ok((parent, _)) = process(pid) else {
                return unknown("unavailable");
            };
            if parent <= 1 {
                return unknown("unregistered");
            }
            pid = parent;
        }
        unknown("ambiguous")
    }

    fn registered(&self, pid: u32) -> Option<Arc<RegisteredMember>> {
        self.members.lock().get(&pid).cloned()
    }

    fn identify_member(
        &self,
        tid: u32,
        pid: u32,
        depth: u32,
        member: Arc<RegisteredMember>,
    ) -> Actor {
        if member.life.alive().unwrap_or(false) {
            Actor::Member {
                tid,
                pid,
                ticks: member.ticks,
                depth,
                member,
            }
        } else {
            Actor::Unknown(tid, "unavailable")
        }
    }
}

enum Actor {
    Unknown(u32, &'static str),
    Member {
        tid: u32,
        pid: u32,
        ticks: u64,
        depth: u32,
        member: Arc<RegisteredMember>,
    },
}

impl Actor {
    fn json(self) -> Value {
        json!(self)
    }
}

impl serde::Serialize for Actor {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut fields = serializer.serialize_map(None)?;
        match self {
            Self::Unknown(tid, reason) => {
                fields.serialize_entry("pid", tid)?;
                fields.serialize_entry("agent_id", &())?;
                fields.serialize_entry("name", &())?;
                fields.serialize_entry("attribution", "unknown")?;
                fields.serialize_entry("reason", reason)?;
            }
            Self::Member {
                tid,
                pid,
                ticks,
                depth,
                member,
            } => {
                fields.serialize_entry("pid", tid)?;
                fields.serialize_entry("member_pid", pid)?;
                fields.serialize_entry("start_ticks", ticks)?;
                fields.serialize_entry("depth", depth)?;
                fields.serialize_entry("agent_id", &member.member.agent_id)?;
                fields.serialize_entry("name", &member.member.name)?;
                fields.serialize_entry("reason", &())?;
                fields.serialize_entry(
                    "attribution",
                    if *depth == 0 { "direct" } else { "descendant" },
                )?;
            }
        }
        fields.end()
    }
}

pub(crate) struct WriteEvent {
    actor: Actor,
    inode: u64,
    fh: u64,
    offset: i64,
    len: usize,
    flags: u32,
    path: std::result::Result<String, &'static str>,
    object_id: Arc<str>,
}

fn process(pid: u32) -> Result<(u32, u64)> {
    parse_stat(&fs::read(format!("/proc/{pid}/stat"))?)
}

fn process_stat(stat: &fs::File) -> Result<(u32, u64)> {
    let mut buf = [0; 4096];
    let n = stat.read_at(&mut buf, 0)?;
    parse_stat(&buf[..n])
}

fn parse_stat(stat: &[u8]) -> Result<(u32, u64)> {
    // Only parse the ASCII fields after comm. Process names can contain ')'
    // or arbitrary bytes, including invalid UTF-8.
    let end = stat
        .iter()
        .rposition(|&byte| byte == b')')
        .context("invalid proc stat")?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])?.split_ascii_whitespace();
    let state = fields.next().context("missing process state")?;
    ensure!(!matches!(state, "Z" | "X" | "x"), "process has exited");
    let parent = fields.next().context("missing parent")?.parse()?;
    let ticks = fields.nth(17).context("missing start time")?.parse()?;
    Ok((parent, ticks))
}

fn tgid(tid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Tgid:"))?
        .trim()
        .parse()
        .ok()
}

// Directory entries are relative to their parent inode. Renaming a directory
// therefore updates all descendant paths without visiting the mounted tree.
#[derive(Default)]
struct Object {
    id: Arc<str>,
    names: Vec<(u64, String)>,
    handles: usize,
    links: usize,
}

#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) recorder: Recorder,
    entries: HashMap<(u64, String), u64>,
    objects: HashMap<u64, Object>,
}

impl Capture {
    fn object(&mut self, ino: u64) -> &mut Object {
        self.objects.entry(ino).or_insert_with(|| Object {
            id: Uuid::new_v4().to_string().into(),
            ..Object::default()
        })
    }

    pub(crate) fn remember(&mut self, parent: u64, name: &std::ffi::OsStr, ino: u64) {
        if !self.recorder.enabled() {
            return;
        }
        let Some(name) = name.to_str() else { return };
        if matches!(name, "." | "..") {
            return;
        }
        let key = (parent, name.to_owned());
        if self.entries.get(&key) == Some(&ino) {
            return;
        }
        self.unlink(&key);
        self.entries.insert(key.clone(), ino);
        self.object(ino).names.push(key);
    }

    fn unlink(&mut self, key: &(u64, String)) {
        if let Some(ino) = self.entries.remove(key) {
            if let Some(obj) = self.objects.get_mut(&ino) {
                obj.names.retain(|entry| entry != key);
                obj.links = obj.links.saturating_sub(1);
                if obj.names.is_empty() && obj.handles == 0 {
                    self.objects.remove(&ino);
                }
            }
        }
    }

    pub(crate) fn forget(&mut self, ino: u64) {
        if self.objects.get(&ino).is_some_and(|o| o.handles == 0) {
            if let Some(obj) = self.objects.remove(&ino) {
                for key in obj.names {
                    self.entries.remove(&key);
                }
            }
        }
    }

    // Called only after a successful CREATE or OPEN. Keep the original
    // writable decision on the handle, since RELEASE can run on another thread.
    pub(crate) fn opened(&mut self, tid: u32, ino: u64, fh: u64, flags: i32) -> bool {
        if !self.recorder.enabled() {
            return false;
        }
        self.object(ino).handles += 1;
        if !self.recorder.writable_handles
            || !matches!(flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR)
        {
            return false;
        }
        let mut row = self.recorder.identify(tid, false).json();
        let path = self.path(ino);
        row["kind"] = json!("handle");
        row["op"] = json!("OPEN_WRITE");
        row["object_id"] = json!(&*self.object(ino).id);
        row["fh"] = json!(fh);
        row["path_status"] = json!(path.as_ref().err().copied().unwrap_or("known"));
        row["path"] = json!(path.ok());
        self.recorder.log(row);
        true
    }

    pub(crate) fn released(&mut self, ino: u64, fh: u64, tracked: bool) {
        if let Some(obj) = self.objects.get_mut(&ino) {
            if tracked {
                self.recorder
                    .log(json!({"kind":"handle", "op":"RELEASE_WRITE",
                    "object_id":&*obj.id, "fh":fh}));
            }
            obj.handles = obj.handles.saturating_sub(1);
            if obj.handles == 0 && obj.names.is_empty() {
                self.objects.remove(&ino);
            }
        }
    }

    fn path(&self, mut ino: u64) -> std::result::Result<String, &'static str> {
        let mut parts = smallvec::SmallVec::<[&str; 8]>::new();
        while ino != 1 {
            let obj = self.objects.get(&ino).ok_or("unresolved")?;
            match obj.names.as_slice() {
                [] => return Err("unlinked"),
                [(parent, name)] => {
                    parts.push(name.as_str());
                    ino = *parent;
                }
                _ => return Err("ambiguous"),
            }
            if parts.len() > 2048 {
                return Err("unresolved");
            }
        }
        parts.reverse();
        Ok(parts.join("/"))
    }

    fn child(&self, parent: u64, name: &str) -> Option<String> {
        let path = self.path(parent).ok()?;
        Some(if path.is_empty() {
            name.into()
        } else {
            format!("{path}/{name}")
        })
    }

    pub(crate) fn entry(
        &self,
        tid: u32,
        op: &str,
        parent: u64,
        name: &std::ffi::OsStr,
        dest: Option<(u64, &std::ffi::OsStr)>,
    ) -> Option<Change> {
        if !self.recorder.enabled() {
            return None;
        }
        let key = (parent, name.to_string_lossy().into_owned());
        let target = dest.and_then(|(p, n)| Some((p, n.to_str()?.to_owned())));
        let mut row = self.recorder.identify(tid, false).json();
        row["op"] = json!(op);
        row["path"] = json!(name.to_str().and_then(|n| self.child(parent, n)));
        row["path_status"] = json!(if row["path"].is_null() {
            "unresolved"
        } else {
            "known"
        });
        if let Some((p, n)) = &target {
            row["new_path"] = json!(self.child(*p, n));
            row["replaced_object_id"] = json!(self
                .entries
                .get(&(*p, n.clone()))
                .and_then(|i| self.objects.get(i))
                .map(|o| &*o.id));
        }
        Some(Change {
            row,
            key: Some(key),
            target,
        })
    }

    pub(crate) fn write(
        &mut self,
        tid: u32,
        ino: u64,
        fh: u64,
        offset: i64,
        len: usize,
        flags: u32,
    ) -> Option<WriteEvent> {
        self.recorder.journal.as_ref()?;
        let actor = self
            .recorder
            .identify(tid, flags & crate::fuser::consts::FUSE_WRITE_CACHE != 0);
        let path = self.path(ino);
        let object_id = self.object(ino).id.clone();
        Some(WriteEvent {
            actor,
            inode: ino,
            fh,
            offset,
            len,
            flags,
            path,
            object_id,
        })
    }

    pub(crate) fn finish_write(&self, event: Option<WriteEvent>, errno: i32) {
        if let (Some(journal), Some(event)) = (&self.recorder.journal, event) {
            journal.push_write(event, errno);
        }
    }

    pub(crate) fn io(
        &self,
        tid: u32,
        ino: u64,
        fh: Option<u64>,
        cached: bool,
        details: impl FnOnce() -> Value,
    ) -> Option<Change> {
        if !self.recorder.enabled() {
            return None;
        }
        let mut row = self.recorder.identify(tid, cached).json();
        row.as_object_mut()?
            .extend(details().as_object_mut().map(std::mem::take)?);
        let path = self.path(ino);
        row["path_status"] = json!(path.as_ref().err().copied().unwrap_or("known"));
        row["path"] = json!(path.ok());
        row["fh"] = json!(fh);
        row["inode"] = json!(ino);
        Some(Change {
            row,
            key: None,
            target: None,
        })
    }

    pub(crate) fn finish(
        &mut self,
        event: Option<Change>,
        ino: Option<u64>,
        fh: Option<u64>,
        errno: i32,
    ) {
        let Some(Change {
            mut row,
            key,
            target,
        }) = event
        else {
            return;
        };
        let ino = ino
            .or_else(|| row["inode"].as_u64())
            .or_else(|| self.entries.get(key.as_ref()?).copied());
        row["kind"] = json!("file");
        row["inode"] = json!(ino);
        row["object_id"] = json!(ino.map(|i| &*self.object(i).id));
        if fh.is_some() {
            row["fh"] = json!(fh);
        }
        row["result"] = json!(if errno == 0 { "ok" } else { "error" });
        row["errno"] = json!(errno);
        if let Some(key) = key.filter(|_| errno == 0) {
            match row["op"].as_str() {
                Some("UNLINK" | "RMDIR") => self.unlink(&key),
                Some("RENAME") => {
                    if let Some((p, n)) = target {
                        if let Some(ino) = ino {
                            if self.entries.get(&(p, n.clone())) != Some(&ino) {
                                let links = self.object(ino).links;
                                self.remember(p, n.as_ref(), ino);
                                self.unlink(&key);
                                self.object(ino).links = links;
                            }
                        } else {
                            self.unlink(&(p, n));
                        }
                    }
                }
                _ => {
                    if let Some(i) = ino {
                        self.remember(key.0, key.1.as_ref(), i);
                    }
                }
            }
        }
        self.recorder.log(row);
    }
}

pub(crate) struct Change {
    row: Value,
    key: Option<(u64, String)>,
    target: Option<(u64, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stat_accepts_non_utf8_comm_and_rejects_exited_tasks() {
        let mut stat = b"123 (more) \xff) S 42".to_vec();
        for _ in 0..17 {
            stat.extend_from_slice(b" 0");
        }
        stat.extend_from_slice(b" 9876");
        assert_eq!(parse_stat(&stat).unwrap(), (42, 9876));
        let state = stat.iter().rposition(|&byte| byte == b'S').unwrap();
        stat[state] = b'Z';
        assert!(parse_stat(&stat).is_err());
    }

    #[test]
    fn exited_member_cannot_be_attributed_through_pidfd() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let stat = fs::File::open(format!("/proc/{pid}/stat")).unwrap();
        let (launcher_pid, ticks) = process(pid).unwrap();
        let member = Member {
            launcher_pid,
            pid,
            agent_id: "member".into(),
            name: "demo".into(),
            started_at: String::new(),
            status: "online".into(),
        };
        let recorder = Recorder::default();
        recorder.members.lock().insert(
            pid,
            Arc::new(RegisteredMember {
                member,
                ticks,
                life: MemberLife::open(pid, stat),
            }),
        );
        let before_exit = recorder.identify(pid, false).json();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(before_exit["agent_id"], "member");
        assert_eq!(
            recorder.identify(pid, false).json()["reason"],
            "unavailable"
        );
    }

    #[test]
    fn reject_recycled_process_and_writeback() {
        let recorder = Recorder::default();
        let pid = std::process::id();
        let (launcher_pid, ticks) = process(pid).unwrap();
        let member = Member {
            launcher_pid,
            pid,
            agent_id: "old".into(),
            name: "demo".into(),
            started_at: String::new(),
            status: "online".into(),
        };
        recorder.members.lock().insert(
            pid,
            Arc::new(RegisteredMember {
                member,
                ticks,
                life: MemberLife::open(pid, fs::File::open(format!("/proc/{pid}/stat")).unwrap()),
            }),
        );
        assert_eq!(recorder.identify(pid, false).json()["agent_id"], "old");
        assert_eq!(recorder.identify(pid, true).json()["reason"], "writeback");

        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        assert_ne!(tid, pid);
        assert_eq!(
            recorder.identify(tid, false).json()["attribution"],
            "direct"
        );
        assert_eq!(recorder.workers.lock().get(&tid), Some(&pid));
        assert_eq!(recorder.identify(tid, false).json()["agent_id"], "old");
        assert_eq!(recorder.identify(tid, true).json()["reason"], "writeback");

        // Simulate a stale entry whose TID now belongs to a child process.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let other = child.id();
        recorder.workers.lock().insert(other, pid);
        let actor = recorder.identify(other, false).json();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(actor["attribution"], "descendant");
        assert!(!recorder.workers.lock().contains_key(&other));

        recorder.members.lock().clear();
        assert!(recorder.identify(tid, false).json()["agent_id"].is_null());
        assert!(!recorder.workers.lock().contains_key(&tid));
    }
}
