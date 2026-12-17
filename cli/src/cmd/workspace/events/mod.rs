//! Capture request identity before the operation. Only the writer touches log files.
mod query;
mod store;
use super::*;
use parking_lot::Mutex;
pub use query::{events, EventArgs};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
pub(crate) use store::Journal;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Recorder {
    journal: Option<Arc<Journal>>,
    pub(crate) mode: EventMode,
    pub(crate) warning: Option<String>,
    members: Arc<Mutex<HashMap<u32, (u64, Member)>>>,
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
        mode: EventMode,
    ) -> Self {
        match Journal::start(path, base, mount, session, mode) {
            Ok(log) => Self {
                journal: Some(Arc::new(log)),
                mode,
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
        let Ok((parent, ticks)) = process(member.pid) else {
            return false;
        };
        if parent != member.launcher_pid {
            return false;
        }
        if !self.enabled() {
            return true;
        }
        let mut members = self.members.lock();
        members.insert(member.pid, (ticks, member.clone()));
        self.log(json!({"kind":"member","op":"JOIN","member":member,"start_ticks":ticks}));
        true
    }

    pub(super) fn offline(&self, member: &Member) {
        let mut members = self.members.lock();
        if members
            .get(&member.pid)
            .is_some_and(|(_, m)| m.agent_id == member.agent_id)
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

    fn actor(&self, tid: u32, cached: bool) -> Value {
        let unknown = |reason: &str| json!({"pid":tid,"agent_id":null,"name":null,"attribution":"unknown","reason":reason});
        if cached {
            return unknown("writeback");
        }
        // A registered leader is already a TGID. Always recheck its parent
        // and start time below, even for adjacent writes to the same handle.
        let leader = self.members.lock().contains_key(&tid);
        let Some(mut pid) = (if leader { Some(tid) } else { tgid(tid) }) else {
            return unknown("unavailable");
        };
        for depth in 0..64 {
            let Ok((parent, ticks)) = process(pid) else {
                return unknown("unavailable");
            };
            if let Some((expected, m)) = self.members.lock().get(&pid) {
                if *expected != ticks || parent != m.launcher_pid {
                    return unknown("pid_reused");
                }
                return json!({"pid":tid, "member_pid":pid, "start_ticks":ticks, "depth":depth,
                    "agent_id":m.agent_id,"name":m.name,"reason":null,
                    "attribution":if depth==0 {"direct"} else {"descendant"}});
            }
            if parent <= 1 {
                return unknown("unregistered");
            }
            pid = parent;
        }
        unknown("ambiguous")
    }
}

fn process(pid: u32) -> Result<(u32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let mut fields = stat
        .rsplit_once(')')
        .context("invalid proc stat")?
        .1
        .split_whitespace();
    let parent = fields.nth(1).context("missing parent")?.parse()?;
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
    id: String,
    names: Vec<(u64, String)>,
    handles: usize,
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
            id: Uuid::new_v4().to_string(),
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

    pub(crate) fn opened(&mut self, ino: u64) {
        if self.recorder.enabled() {
            self.object(ino).handles += 1;
        }
    }

    pub(crate) fn released(&mut self, ino: u64) {
        if let Some(obj) = self.objects.get_mut(&ino) {
            obj.handles = obj.handles.saturating_sub(1);
            if obj.handles == 0 && obj.names.is_empty() {
                self.objects.remove(&ino);
            }
        }
    }

    fn path(&self, mut ino: u64) -> std::result::Result<String, &'static str> {
        let mut parts = Vec::new();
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
        let mut row = self.recorder.actor(tid, false);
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
                .map(|o| &o.id));
        }
        Some(Change {
            row,
            key: Some(key),
            target,
        })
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
        let mut row = self.recorder.actor(tid, cached);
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
        row["object_id"] = json!(ino.map(|i| self.object(i).id.clone()));
        if fh.is_some() {
            row["fh"] = json!(fh);
        }
        row["result"] = json!(if errno == 0 { "ok" } else { "error" });
        row["errno"] = json!(errno);
        if row["op"] == "WRITE" {
            row["written_bytes"] = if errno == 0 {
                row["requested_bytes"].clone()
            } else {
                json!(0)
            };
        }
        if let Some(key) = key.filter(|_| errno == 0) {
            match row["op"].as_str() {
                Some("UNLINK" | "RMDIR") => self.unlink(&key),
                Some("RENAME") => {
                    if let Some((p, n)) = target {
                        if let Some(ino) = ino {
                            if self.entries.get(&(p, n.clone())) != Some(&ino) {
                                self.remember(p, n.as_ref(), ino);
                                self.unlink(&key);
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
        recorder.members.lock().insert(pid, (ticks + 1, member));
        assert_eq!(recorder.actor(pid, false)["reason"], "pid_reused");
        assert_eq!(recorder.actor(pid, true)["reason"], "writeback");
    }
}
