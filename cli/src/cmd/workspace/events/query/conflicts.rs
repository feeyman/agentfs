//! Advisory, single-session replay. No state is installed on the FUSE write path.
use super::*;

#[derive(Debug, clap::Args)]
pub struct ConflictArgs {
    /// Agent ID or overlay database path
    db: String,
    /// Select a recorded mount session by UUID
    #[arg(long)]
    session: Option<String>,
    /// Inclusive interval between changes to the same target
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=86400))]
    window_seconds: u32,
    /// Replay this session, then follow updates until unmount
    #[arg(long)]
    watch: bool,
    /// JSON watch prints one update per line, keyed by session, trigger and first sequence
    #[arg(long, default_value = "table", value_parser = ["table", "json"])]
    format: String,
}

#[derive(Clone, Serialize)]
struct Evidence {
    seq: u64,
    time: DateTime<Utc>,
    agent_id: String,
    name: String,
    op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fh: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    object_id: Option<String>,
}

impl Evidence {
    fn read(row: &Value, op: &str) -> std::result::Result<Self, &'static str> {
        let time = row["time"]
            .as_str()
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            .ok_or("invalid_time")?;
        let agent = row["agent_id"]
            .as_str()
            .filter(|_| matches!(row["attribution"].as_str(), Some("direct" | "descendant")))
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or(if row["reason"] == "writeback" {
                "writeback"
            } else {
                "unknown_member"
            })?;
        Ok(Self {
            seq: row["seq"].as_u64().unwrap(), // checked by Reader
            time,
            agent_id: agent.to_string(),
            name: row["name"].as_str().unwrap_or("?").to_owned(),
            op: op.to_owned(),
            source_path: (op == "RENAME")
                .then(|| row["path"].as_str().map(str::to_owned))
                .flatten(),
            fh: row["fh"].as_u64(),
            object_id: row["object_id"].as_str().map(str::to_owned),
        })
    }
}

#[derive(Clone, Serialize)]
struct Alert {
    reason: &'static str,
    path: Option<String>,
    first: Evidence,
    trigger: Evidence,
    last: Evidence,
    count: u64,
}

struct Recent {
    last: Evidence,
    alert: Option<Alert>,
}

struct Replay {
    window: chrono::Duration,
    recent: HashMap<String, Recent>,
    last_time: Option<DateTime<Utc>>,
    last_sweep: Option<DateTime<Utc>>,
    gaps_seen: usize,
    unknown: BTreeMap<&'static str, u64>,
    // Coalesce switches across polls, emit only changes since the last poll.
    // A single rename may affect several holders and both operands.
    updates: BTreeMap<(u64, u64), Alert>,
    handles: HashMap<String, BTreeMap<u64, Evidence>>,
    departed: HashSet<String>,
    writable_handles: bool,
}

impl Replay {
    fn new(seconds: u32, writable_handles: bool) -> Self {
        Self {
            window: chrono::Duration::seconds(seconds.into()),
            recent: HashMap::new(),
            last_time: None,
            last_sweep: None,
            gaps_seen: 0,
            unknown: BTreeMap::new(),
            updates: BTreeMap::new(),
            handles: HashMap::new(),
            departed: HashSet::new(),
            writable_handles,
        }
    }

    fn uncertain(&mut self, reason: &'static str) {
        *self.unknown.entry(reason).or_default() += 1;
        self.recent.clear();
    }

    fn check_holders(
        &mut self,
        object: Option<&str>,
        path: Option<&str>,
        trigger: &Evidence,
        reason: &'static str,
    ) {
        let Some(holders) = object.and_then(|id| self.handles.get(id)) else {
            return;
        };
        // Report only the first overlap between two members, regardless
        // of how many writable descriptors either member has open.
        if trigger.op == "OPEN_WRITE" && holders.values().any(|h| h.agent_id == trigger.agent_id) {
            return;
        }
        let mut seen = HashSet::new();
        for first in holders.values() {
            if first.agent_id == trigger.agent_id || !seen.insert(&first.agent_id) {
                continue;
            }
            self.updates.insert(
                (trigger.seq, first.seq),
                Alert {
                    reason,
                    path: path.map(str::to_owned),
                    first: first.clone(),
                    trigger: trigger.clone(),
                    last: trigger.clone(),
                    count: 1,
                },
            );
        }
    }

    fn handle(&mut self, row: &Value) {
        let (Some(object), Some(fh)) = (row["object_id"].as_str(), row["fh"].as_u64()) else {
            self.handles.clear();
            return self.uncertain("invalid_handle");
        };
        match row["op"].as_str() {
            Some("RELEASE_WRITE") => {
                if let Some(holders) = self.handles.get_mut(object) {
                    holders.remove(&fh);
                    if holders.is_empty() {
                        self.handles.remove(object);
                    }
                }
            }
            Some("OPEN_WRITE") => {
                let current = match Evidence::read(row, "OPEN_WRITE") {
                    Ok(e) => e,
                    Err(reason) => {
                        *self.unknown.entry(reason).or_default() += 1;
                        return;
                    }
                };
                // A slow OPEN may finish after its member has left.
                if self.departed.contains(&current.agent_id) {
                    return;
                }
                let path = row["path"]
                    .as_str()
                    .filter(|_| row["path_status"] == "known");
                if path.is_none() {
                    *self.unknown.entry("unknown_path").or_default() += 1;
                }
                self.check_holders(Some(object), path, &current, "overlapping_writers");
                self.handles
                    .entry(object.to_owned())
                    .or_default()
                    .insert(fh, current);
            }
            _ => {
                self.handles.clear();
                self.uncertain("invalid_handle");
            }
        }
    }

    fn observe(&mut self, row: Value, gaps: usize, workspace: &str, session: &str) {
        if gaps != self.gaps_seen {
            self.recent.clear();
            self.handles.clear();
            self.gaps_seen = gaps;
        }
        if row["version"] != 1 || row["workspace_id"] != workspace || row["session_id"] != session {
            self.handles.clear();
            return self.uncertain("invalid_record");
        }
        if row["kind"] == "handle" {
            if !self.writable_handles {
                return self.uncertain("invalid_record");
            }
            return self.handle(&row);
        }
        if self.writable_handles && row["kind"] == "member" && row["op"] == "LEAVE" {
            if let Some(id) = row["agent_id"].as_str() {
                self.departed.insert(id.to_owned());
                self.handles.retain(|_, holders| {
                    holders.retain(|_, e| e.agent_id != id);
                    !holders.is_empty()
                });
            }
            return;
        }
        if row["kind"] != "file" || row["result"] != "ok" {
            return;
        }
        let Some(op @ ("WRITE" | "TRUNCATE" | "RENAME" | "UNLINK" | "CREATE" | "RMDIR")) =
            row["op"].as_str()
        else {
            return;
        };
        if op == "WRITE" && row["written_bytes"] == 0 {
            return;
        }
        let Some(path) = row["path"]
            .as_str()
            .filter(|_| row["path_status"] == "known")
        else {
            return self.uncertain("unknown_path");
        };
        if self.writable_handles
            && matches!(op, "UNLINK" | "RENAME")
            && row["object_id"].as_str().is_none()
        {
            *self.unknown.entry("unknown_object").or_default() += 1;
        }
        if op == "UNLINK" && self.writable_handles {
            match Evidence::read(&row, op) {
                Ok(e) => {
                    self.check_holders(e.object_id.as_deref(), Some(path), &e, "unlink_while_open")
                }
                Err(reason) => *self.unknown.entry(reason).or_default() += 1,
            }
        }
        if matches!(op, "UNLINK" | "CREATE" | "RMDIR") {
            self.recent.remove(path);
            return;
        }
        let target = if op == "RENAME" {
            let Some(target) = row["new_path"].as_str() else {
                return self.uncertain("unknown_path");
            };
            if path == target
                || (row["object_id"].is_string() && row["object_id"] == row["replaced_object_id"])
            {
                return;
            }
            self.recent.remove(path);
            target
        } else {
            path
        };
        let current = match Evidence::read(&row, op) {
            Ok(e) => e,
            Err("invalid_time") => return self.uncertain("invalid_time"),
            Err(reason) => {
                *self.unknown.entry(reason).or_default() += 1;
                self.recent.remove(target);
                return;
            }
        };
        if op == "RENAME" {
            self.check_holders(
                current.object_id.as_deref(),
                Some(target),
                &current,
                "rename_while_open",
            );
            self.check_holders(
                row["replaced_object_id"].as_str(),
                Some(target),
                &current,
                "replace_while_open",
            );
        }
        let time = current.time;
        if self.last_time.is_some_and(|last| time < last) {
            self.uncertain("clock_reversed");
            self.last_sweep = None;
        }
        self.last_time = Some(time);
        if self.last_sweep.is_none_or(|last| time - last > self.window) {
            self.recent.retain(|_, r| time - r.last.time <= self.window);
            self.last_sweep = Some(time);
        }

        let Some(previous) = self.recent.get_mut(target) else {
            self.recent.insert(
                target.to_owned(),
                Recent {
                    last: current,
                    alert: None,
                },
            );
            return;
        };
        let last = std::mem::replace(&mut previous.last, current);
        let current = &previous.last;
        if time - last.time > self.window {
            previous.alert = None;
            return;
        }
        if last.agent_id == current.agent_id {
            return;
        }
        // The previous writer belongs to the active pair. A third member
        // starts a new group, as does a long pause between switches.
        let alert = match &mut previous.alert {
            Some(a)
                if time - a.last.time <= self.window
                    && (current.agent_id == a.first.agent_id
                        || current.agent_id == a.trigger.agent_id) =>
            {
                a.last = current.clone();
                a.count += 1;
                a
            }
            slot => slot.insert(Alert {
                reason: "rapid_overwrite",
                path: Some(target.to_owned()),
                first: last,
                trigger: current.clone(),
                last: current.clone(),
                count: 1,
            }),
        };
        self.updates
            .insert((alert.trigger.seq, alert.first.seq), alert.clone());
    }
}

pub fn conflicts(opts: ConflictArgs) -> Result<()> {
    let history = history(Some(&opts.db), None, opts.session.is_some())?;
    let Selection {
        sid,
        mode,
        dir,
        mut live_info,
        writable_handles,
    } = history.select(opts.session, opts.watch)?;
    let mut reader = Reader::default();
    let mut replay = Replay::new(opts.window_seconds, writable_handles);
    let mut gaps = Vec::new();
    let mut first = true;
    loop {
        let end = read(&dir.join("end.json")).ok();
        let running = live_info.is_some() && end.is_none();
        let before = (gaps.len(), replay.unknown.clone());
        reader.scan(&dir, running, &mut gaps, |row, n| {
            replay.observe(row, n, &history.id, &sid)
        })?;
        finish_scan(
            &reader,
            end.as_ref(),
            running,
            live_info.as_ref(),
            &mut gaps,
        );
        if let Some(lost) = end
            .as_ref()
            .and_then(|e| e["lost"].as_u64())
            .filter(|n| *n > 0)
        {
            if gaps.is_empty() {
                gaps.push(json!({"reason":"writer_degraded","lost_count":lost}));
            }
        }
        if first
            || !running
            || !replay.updates.is_empty()
            || gaps.len() != before.0
            || replay.unknown != before.1
        {
            let incomplete = !gaps.is_empty() || !replay.unknown.is_empty();
            let items: Vec<_> = std::mem::take(&mut replay.updates).into_values().collect();
            if opts.format == "json" {
                println!(
                    "{}",
                    json!({"version": if writable_handles {2} else {1},"workspace_id":history.id,"session_id":sid,
                    "event_mode":mode,"writable_handles":writable_handles,"window_seconds":opts.window_seconds,"running":running,
                    "last_seq":reader.last,"incomplete":incomplete,"gaps":gaps,
                    "unknown":replay.unknown,"items":items})
                );
            } else {
                println!(
                    "Session {sid}  {}s  {}  through #{}  writable handles {}",
                    opts.window_seconds,
                    if running { "active" } else { "stopped" },
                    reader.last,
                    if writable_handles {
                        "recorded"
                    } else {
                        "unavailable"
                    }
                );
                let rows = items
                    .iter()
                    .map(|a| {
                        let actor = |e: &Evidence| {
                            format!("{}@{} {}", e.name.escape_debug(), e.agent_id, e.op)
                        };
                        let mut path = a
                            .path
                            .as_deref()
                            .unwrap_or("<unknown>")
                            .escape_debug()
                            .to_string();
                        if let Some(source) = &a.trigger.source_path {
                            path = format!("{} -> {path}", source.escape_debug());
                        }
                        vec![
                            a.reason.to_owned(),
                            path,
                            actor(&a.first),
                            actor(&a.trigger),
                            format!("{}/{}/{}", a.first.seq, a.trigger.seq, a.last.seq),
                            a.first.time.to_rfc3339(),
                            a.last.time.to_rfc3339(),
                            a.count.to_string(),
                        ]
                    })
                    .collect::<Vec<_>>();
                render_table(
                    &[
                        "REASON", "TARGET", "FIRST", "TRIGGER", "SEQ", "FROM", "TO", "COUNT",
                    ],
                    &rows,
                    &[7],
                );
                if incomplete {
                    eprintln!(
                        "Incomplete evidence. Gaps {}  Unknown {}",
                        json!(gaps),
                        json!(replay.unknown)
                    );
                }
            }
            io::stdout().flush()?;
        }
        if !opts.watch || !running {
            break;
        }
        first = false;
        live_info = refresh(&opts.db, &sid, &dir).context("Watch disconnected")?;
    }
    Ok(())
}
