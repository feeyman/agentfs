mod conflicts;
use super::*;
pub use conflicts::{conflicts, ConflictArgs};
#[derive(Debug, clap::Args)]
pub struct EventArgs {
    /// Agent ID or overlay database path
    #[arg(
        required_unless_present = "workspace_id",
        conflicts_with = "workspace_id"
    )]
    db: Option<String>,
    /// View stored history without resolving a DB
    #[arg(long)]
    workspace_id: Option<String>,
    /// Select a recorded mount session by UUID
    #[arg(long)]
    session: Option<String>,
    /// List recorded sessions
    #[arg(long)]
    sessions: bool,
    /// Match a display name or unknown
    #[arg(long, conflicts_with = "agent_id")]
    agent: Option<String>,
    /// Match one member UUID
    #[arg(long)]
    agent_id: Option<String>,
    /// Exact workspace-relative path, including either end of a rename
    #[arg(long)]
    path: Option<String>,
    /// Inclusive start (RFC 3339, 30m, 1h, 7d)
    #[arg(long)]
    since: Option<String>,
    /// Exclusive end (RFC 3339 or relative duration)
    #[arg(long)]
    until: Option<String>,
    /// Resume a cursor with the same filters
    #[arg(long)]
    after: Option<String>,
    /// Page from oldest to newest (1-1000). Default view shows the latest 100
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..=1000))]
    limit: Option<u32>,
    /// Summarize matching operations by member instance
    #[arg(long,conflicts_with_all=["after","limit","watch","sessions"])]
    stat: bool,
    /// Follow the active session until unmount
    #[arg(long, conflicts_with = "sessions")]
    watch: bool,
    #[arg(long,default_value="table",value_parser=["table","json"])]
    format: String,
}
use anyhow::bail;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chrono::{DateTime, Utc};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    io::{BufRead, BufReader, Seek, Write},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

fn time(value: &str) -> Result<DateTime<Utc>> {
    for (suffix, unit) in [("s", 1), ("m", 60), ("h", 3600), ("d", 86400)] {
        if let Some(number) = value.strip_suffix(suffix) {
            let n = number.parse::<i64>()?;
            ensure!(n >= 0, "Invalid relative time");
            let delta = n
                .checked_mul(unit)
                .and_then(chrono::Duration::try_seconds)
                .context("Duration too large")?;
            return Utc::now()
                .checked_sub_signed(delta)
                .context("Time out of range");
        }
    }
    Ok(value.parse()?)
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    session: String,
    filter: String,
    seq: u64,
    upper: Option<u64>,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
}

impl EventArgs {
    fn matches(&self, row: &Value, c: &Cursor) -> bool {
        if row["kind"] != "file" {
            return false;
        }
        if let Some(name) = &self.agent {
            if name == "unknown" {
                if !row["agent_id"].is_null() {
                    return false;
                }
            } else if row["name"] != name.as_str() {
                return false;
            }
        }
        if self
            .agent_id
            .as_ref()
            .is_some_and(|id| row["agent_id"] != id.as_str())
        {
            return false;
        }
        if self
            .path
            .as_ref()
            .is_some_and(|path| row["path"] != path.as_str() && row["new_path"] != path.as_str())
        {
            return false;
        }
        if c.since.is_some() || c.until.is_some() {
            let Some(t) = row["time"]
                .as_str()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok())
            else {
                return false;
            };
            if c.since.is_some_and(|v| t < v) || c.until.is_some_and(|v| t >= v) {
                return false;
            }
        }
        true
    }
}

#[derive(Default, serde::Serialize)]
struct WriteCount {
    requests: u64,
    bytes: u64,
}

#[derive(Default)]
struct WriteAttribution {
    attributed: WriteCount,
    writeback: WriteCount,
    other_unknown: WriteCount,
}

impl WriteAttribution {
    fn update(&mut self, row: &Value) {
        if row["op"] != "WRITE" || row["result"] != "ok" {
            return;
        }
        let count = if row["reason"] == "writeback" {
            &mut self.writeback
        } else if row["agent_id"].is_string() {
            &mut self.attributed
        } else {
            &mut self.other_unknown
        };
        count.requests += 1;
        count.bytes += row["written_bytes"].as_u64().unwrap_or(0);
    }

    fn percent(&self) -> Option<f64> {
        let bytes = self.attributed.bytes + self.writeback.bytes + self.other_unknown.bytes;
        (bytes > 0).then(|| 100.0 * self.attributed.bytes as f64 / bytes as f64)
    }

    fn json(&self, mode: &Value) -> Value {
        json!({"scope":"matching_recorded_successful_fuse_writes",
               "event_mode":mode,
               "attributed":self.attributed,"unknown_writeback":self.writeback,
               "other_unknown":self.other_unknown,"attributed_bytes_percent":self.percent()})
    }
}

#[derive(Default)]
struct Stat {
    name: String,
    ok: u64,
    failed: u64,
    paths: HashSet<String>,
    bytes: u64,
}
impl Stat {
    fn update(&mut self, row: &Value) {
        self.name = row["name"].as_str().unwrap_or("unknown").into();
        if row["result"] == "ok" {
            self.ok += 1;
            self.bytes += row["written_bytes"].as_u64().unwrap_or(0);
            for key in ["path", "new_path"] {
                if let Some(path) = row[key].as_str() {
                    self.paths.insert(path.into());
                }
            }
        } else {
            self.failed += 1;
        }
    }
}

fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

// The control socket closes before the last recorder publishes end.json.
// Only accept a marker from the watched session, never infer a clean exit
// from a lost connection or follow a replacement mount.
fn wait_for_end(dir: &Path) -> bool {
    let marker = dir.join("end.json");
    for _ in 0..25 {
        if marker.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    marker.exists()
}

fn live(identity: Identity) -> Result<Option<(String, Value)>> {
    runtime()?.block_on(live_status(identity))
}

async fn live_status(identity: Identity) -> Result<Option<(String, Value)>> {
    let record = identity.record()?;
    if !record.try_exists()? {
        return Ok(None);
    }
    let session: Session = serde_json::from_slice(&fs::read(record)?)?;
    if start_ticks(session.pid).ok() != Some(session.start_ticks) {
        return Ok(None);
    }
    ensure!(
        session.events_v1,
        "Active service has no events support. Upgrade to fix8"
    );
    let mut client = client::connect(identity, None, true).await?;
    let status = match receive(&mut client).await? {
        Response::Events(info) => info,
        Response::Error(e) => bail!("{e}"),
        _ => bail!("Expected event status"),
    };
    Ok(Some((session.session_id, status)))
}

fn gap(from: u64, to: u64, reason: &str) -> Value {
    json!({"first_seq":from,"last_seq":to,"lost_count":to-from+1,"reason":reason})
}

// Follow each segment from its last complete line. Never hold up a FUSE
// request or keep a retired segment open while the consumer is idle.
#[derive(Default)]
struct Reader {
    offsets: BTreeMap<PathBuf, u64>,
    last: u64,
}
impl Reader {
    fn scan(
        &mut self,
        dir: &Path,
        active: bool,
        gaps: &mut Vec<Value>,
        mut accept: impl FnMut(Value, usize),
    ) -> Result<()> {
        let mut segments = vec![];
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|e| e == "jsonl")
            {
                segments.push(entry.path());
            }
        }
        segments.sort();
        for path in segments {
            let mut file = BufReader::new(fs::File::open(&path)?);
            let offset = self.offsets.entry(path).or_default();
            file.seek(io::SeekFrom::Start(*offset))?;
            let mut line = Vec::new();
            loop {
                line.clear();
                let n = file.read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                if line.last() != Some(&b'\n') {
                    if !active {
                        gaps.push(json!({"reason":"truncated_tail"}));
                    }
                    break;
                }
                *offset += n as u64;
                let Ok(row) = serde_json::from_slice::<Value>(&line) else {
                    gaps.push(json!({"reason":"corrupt_record"}));
                    continue;
                };
                let Some(seq) = row["seq"].as_u64().filter(|s| *s > self.last) else {
                    gaps.push(json!({"reason":"invalid_sequence"}));
                    continue;
                };
                if seq > self.last + 1 {
                    gaps.push(gap(
                        self.last + 1,
                        seq - 1,
                        if self.last == 0 { "expired" } else { "missing" },
                    ));
                }
                self.last = seq;
                accept(row, gaps.len());
            }
        }
        Ok(())
    }
}

// One reader per live diff. Keep path history across refreshes even when a
// file temporarily disappears from the diff. Never follow another session.
#[derive(Default)]
pub(crate) struct PathAgents {
    session: Option<String>,
    reader: Reader,
    names: HashMap<String, BTreeSet<String>>,
    incomplete: bool,
}

impl PathAgents {
    pub(crate) async fn refresh(&mut self, db: &str) -> Result<()> {
        let path = Path::new(db);
        let (sid, info) = live_status(Identity::read(path)?)
            .await?
            .context("--by-agent requires an active Fix8 or newer mount")?;
        let dir = Path::new(info["directory"].as_str().context(
            "Event recording disabled or unavailable. Omit --by-agent or start a mount with events enabled"
        )?);
        let workspace = store::workspace(path)?;
        ensure!(
            self.session.as_ref().is_none_or(|old| old == &sid),
            "Mount session changed. Restart diff --by-agent"
        );
        if self.session.is_none() {
            let meta = read(&dir.join("session.json"))?;
            ensure!(
                meta["session_id"] == sid && meta["workspace_id"] == workspace,
                "Event identity mismatch"
            );
            self.session = Some(sid.clone());
        }
        let mut gaps = Vec::new();
        let mut missing = info["failed"] == true || info["lost"].as_u64().unwrap_or(0) > 0;
        let names = &mut self.names;
        self.reader.scan(dir, true, &mut gaps, |row, _| {
            if row["session_id"] != sid || row["workspace_id"] != workspace {
                missing = true;
                return;
            }
            if row["kind"] != "file" || row["result"] != "ok" {
                return;
            }
            let name = match (
                row["attribution"].as_str(),
                row["agent_id"].as_str(),
                row["name"].as_str(),
            ) {
                (Some("direct" | "descendant"), Some(_), Some(name))
                    if validate_name(name).is_ok() =>
                {
                    name
                }
                _ => "unknown",
            };
            for key in ["path", "new_path"] {
                if let Some(path) = row[key].as_str() {
                    let set = match names.get_mut(path) {
                        Some(set) => set,
                        None => names.entry(path.to_owned()).or_default(),
                    };
                    if !set.contains(name) {
                        set.insert(name.to_owned());
                    }
                }
            }
        })?;
        self.incomplete |= missing || !gaps.is_empty();
        Ok(())
    }

    pub(crate) fn label(&self, path: &str) -> String {
        let mut label = self.names.get(path).map_or_else(
            || "unknown".into(),
            |names| {
                names
                    .iter()
                    .map(|s| s.replace('\\', "\\\\").replace('+', "\\+"))
                    .collect::<Vec<_>>()
                    .join("+")
            },
        );
        if self.incomplete {
            label.push_str("+?");
        }
        label
    }
}

fn recorded_sessions(
    work: &Path,
    id: &str,
    active: Option<&(String, Value)>,
) -> Result<Vec<Value>> {
    let mut sessions = vec![];
    for entry in fs::read_dir(work).context("No recorded history for this workspace")? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let manifest = dir.join("session.json");
        if !manifest.try_exists()? {
            continue;
        }
        let mut meta = match read(&manifest) {
            Ok(meta) => meta,
            Err(e) => {
                eprintln!(
                    "Warning: invalid event manifest {}: {e}",
                    manifest.display()
                );
                continue;
            }
        };
        ensure!(
            meta["workspace_id"] == id && meta["session_id"].as_str() == entry.file_name().to_str(),
            "Event identity mismatch"
        );
        let end = read(&dir.join("end.json")).ok();
        meta["ended_at"] = json!(end.as_ref().map(|m| &m["ended_at"]));
        let earliest = fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|p| p.file_stem()?.to_str()?.parse::<u64>().ok())
            .min();
        meta["first_seq"] = json!(earliest);
        let expired = earliest != Some(1);
        let losses = end
            .as_ref()
            .and_then(|v| v["lost"].as_u64())
            .unwrap_or_default();
        meta["status"] = json!(if expired {
            "expired"
        } else if losses > 0 {
            "incomplete"
        } else if end.is_some() {
            "ended"
        } else if active
            .as_ref()
            .is_some_and(|(s, _)| meta["session_id"] == s.as_str())
        {
            "active"
        } else {
            "incomplete"
        });
        sessions.push(meta);
    }
    sessions.sort_by_key(|s| s["started_at"].as_str().unwrap_or_default().to_string());
    Ok(sessions)
}

pub(crate) fn checkpoint_position(id: &str) -> Result<Value> {
    let work = store::root()?.join(id);
    if !work.try_exists()? {
        return Ok(json!({"status":"missing"}));
    }
    let Some(last) = recorded_sessions(&work, id, None)?.pop() else {
        return Ok(json!({"status":"missing"}));
    };
    let session = last["session_id"].as_str().context("Missing session ID")?;
    let end = read(&work.join(session).join("end.json")).unwrap_or_default();
    Ok(json!({"session_id": session, "status": last["status"],
        "persisted": end["persisted"], "lost": end["lost"]}))
}

struct History {
    id: String,
    active: Option<(String, Value)>,
    work: PathBuf,
    sessions: Vec<Value>,
}

fn history(
    db: Option<&str>,
    workspace_id: Option<String>,
    allow_disabled: bool,
) -> Result<History> {
    let (id, active, work) = if let Some(db) = db {
        let (path, identity) = client::resolve(db)?;
        let active = live(identity)?;
        let id = store::workspace(&path)?;
        let mut work = store::root()?.join(&id);
        if let Some((_, info)) = &active {
            if let Some(location) = info["directory"].as_str() {
                work = Path::new(location)
                    .parent()
                    .context("Invalid event directory")?
                    .to_owned();
            } else if !allow_disabled {
                bail!("Event recording disabled or unavailable for this mount");
            }
        }
        (id, active, work)
    } else {
        let id = workspace_id.context("Missing workspace ID")?;
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid workspace ID"
        );
        let work = store::root()?.join(&id);
        (id, None, work)
    };
    let sessions = recorded_sessions(&work, &id, active.as_ref())?;
    Ok(History {
        id,
        active,
        work,
        sessions,
    })
}

struct Selection {
    writable_handles: bool,
    sid: String,
    mode: Value,
    dir: PathBuf,
    live_info: Option<Value>,
}

impl History {
    fn select(&self, requested: Option<String>, watch: bool) -> Result<Selection> {
        let History {
            sessions,
            active,
            work,
            ..
        } = self;
        let sid = requested
            .or_else(|| active.as_ref().map(|a| a.0.clone()))
            .or_else(|| {
                sessions
                    .last()?
                    .get("session_id")?
                    .as_str()
                    .map(str::to_owned)
            })
            .context("No recorded sessions")?;
        let meta = sessions
            .iter()
            .find(|s| s["session_id"] == sid)
            .context("Session not found in this workspace")?;
        let mode = meta["event_mode"].clone();
        let dir = work.join(&sid);
        let current = active.as_ref().filter(|a| a.0 == sid);
        ensure!(
            !watch || current.is_some(),
            "No active session to follow. Retry without --watch"
        );
        Ok(Selection {
            writable_handles: meta["writable_handles"] == true,
            sid,
            mode,
            dir,
            live_info: current.map(|a| a.1.clone()),
        })
    }
}

fn refresh(db: &str, sid: &str, dir: &Path) -> Result<Option<Value>> {
    std::thread::sleep(Duration::from_millis(250));
    if dir.join("end.json").exists() {
        return Ok(None);
    }
    let identity = client::resolve(db)?.1;
    match live(identity) {
        Ok(info) => Ok(info.filter(|a| a.0 == sid).map(|a| a.1)),
        Err(_) if wait_for_end(dir) => Ok(None),
        Err(e) => Err(e),
    }
}

fn finish_scan(
    reader: &Reader,
    end: Option<&Value>,
    running: bool,
    live_info: Option<&Value>,
    gaps: &mut Vec<Value>,
) {
    if let Some(end) = end {
        let last = end["last_seq"].as_u64().unwrap_or_default();
        if last > reader.last {
            gaps.push(gap(
                reader.last + 1,
                last,
                if reader.last == 0 {
                    "expired"
                } else {
                    "missing_tail"
                },
            ));
        }
    } else if !running {
        gaps.push(json!({"reason":"unclean_shutdown","first_seq":reader.last+1}));
    }
    if let Some(info) = live_info {
        if info["failed"] == true || info["lost"].as_u64().unwrap_or_default() > 0 {
            let warning = json!({"reason":"writer_degraded","lost_count":info["lost"]});
            if gaps.last() != Some(&warning) {
                gaps.push(warning);
            }
        }
    }
}

pub fn events(opts: EventArgs) -> Result<()> {
    use sha2::{Digest, Sha256};
    let history = history(
        opts.db.as_deref(),
        opts.workspace_id.clone(),
        opts.sessions || opts.session.is_some(),
    )?;
    let json = opts.format == "json";
    if opts.sessions {
        if json {
            println!("{}", serde_json::to_string(&history.sessions)?);
        } else {
            println!("SESSION  STARTED  ENDED  FIRST_SEQ  STATUS");
            for s in history.sessions {
                println!(
                    "{}  {}  {}  {}  {}",
                    s["session_id"].as_str().unwrap_or("?"),
                    s["started_at"].as_str().unwrap_or("?"),
                    s["ended_at"].as_str().unwrap_or("-"),
                    s["first_seq"],
                    s["status"].as_str().unwrap_or("?")
                );
            }
        }
        return Ok(());
    }
    let Selection {
        sid,
        mode,
        dir,
        mut live_info,
        ..
    } = history.select(opts.session.clone(), opts.watch)?;
    let id = history.id;
    let filter = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            &id,
            &opts.agent,
            &opts.agent_id,
            &opts.path,
            &opts.since,
            &opts.until
        ))?)
    );
    let mut cursor = if let Some(after) = &opts.after {
        let c: Cursor = serde_json::from_slice(&B64.decode(after).context("Invalid cursor")?)?;
        ensure!(
            c.session == sid && c.filter == filter,
            "Cursor belongs to another session or filter"
        );
        c
    } else {
        Cursor {
            session: sid.clone(),
            filter,
            seq: 0,
            upper: None,
            since: opts.since.as_deref().map(time).transpose()?,
            until: opts.until.as_deref().map(time).transpose()?,
        }
    };
    if let (Some(a), Some(b)) = (cursor.since, cursor.until) {
        ensure!(a < b, "--since must precede --until");
    }
    if opts.watch {
        cursor.upper = None;
    }
    let mut reader = Reader::default();
    let mut first = true;
    let watch_widths = (opts.watch && !json).then(|| {
        let columns = terminal_size::terminal_size_of(io::stdout())
            .map(|(width, _)| usize::from(width.0))
            .unwrap_or(150);
        watch_layout(columns)
    });
    let mut gaps = Vec::new();
    loop {
        let end = read(&dir.join("end.json")).ok();
        let running = live_info.is_some() && end.is_none();
        let previous_gaps = gaps.len();
        let mut attribution = WriteAttribution::default();
        let mut counts = BTreeMap::<String, Stat>::new();
        let mut items = VecDeque::new();
        let mut more = false;
        let limit = opts.limit.unwrap_or(100) as usize;
        let recent = first && opts.after.is_none() && (opts.limit.is_none() || opts.watch);
        reader.scan(&dir, running, &mut gaps, |row, _| {
            let seq = row["seq"].as_u64().unwrap();
            if seq <= cursor.seq
                || cursor.upper.is_some_and(|upper| seq > upper)
                || !opts.matches(&row, &cursor)
            {
                return;
            }
            if opts.stat {
                attribution.update(&row);
                counts
                    .entry(row["agent_id"].as_str().unwrap_or("unknown").into())
                    .or_default()
                    .update(&row);
            } else if !opts.watch || recent {
                if items.len() == limit {
                    if recent {
                        items.pop_front();
                    } else {
                        more = true;
                        return;
                    }
                }
                items.push_back(row);
            } else {
                items.push_back(row);
            }
        })?;
        finish_scan(
            &reader,
            end.as_ref(),
            running,
            live_info.as_ref(),
            &mut gaps,
        );
        if first
            && opts.after.is_some()
            && gaps.iter().any(|g| {
                g["reason"] == "expired" && g["last_seq"].as_u64().unwrap_or(0) > cursor.seq
            })
        {
            bail!(
                "Cursor expired. History gap {}. Retry without --after",
                gaps[0]
            );
        }
        if opts.stat {
            for (agent_id, s) in counts {
                items.push_back(json!({"agent_id":agent_id,"name":s.name,"success":s.ok,"failed":s.failed,"paths":s.paths.len(),"written_bytes":s.bytes}));
            }
        }
        if !opts.watch {
            cursor.upper.get_or_insert(reader.last);
        }
        cursor.seq = if more {
            items.back().unwrap()["seq"].as_u64().unwrap()
        } else {
            cursor.upper.unwrap_or(reader.last)
        };
        let next = B64.encode(serde_json::to_vec(&cursor)?);
        let status = if !gaps.is_empty() {
            "incomplete"
        } else if running {
            "active"
        } else {
            "ended"
        };
        if opts.watch && json {
            for row in &items {
                println!("{row}");
            }
            if first || !running || !items.is_empty() || gaps.len() != previous_gaps {
                println!(
                    "{}",
                    json!({"kind":"status","status":status,"session_id":sid,"cursor":next,"gaps":gaps})
                );
            }
        } else if json {
            let mut page = json!({"version":1,"workspace_id":id,"session_id":sid,"items":items,
                "next_cursor":if more{Some(&next)}else{None},"cursor":next,"has_more":more,"gaps":gaps,"status":status});
            if opts.stat {
                page["write_attribution"] = attribution.json(&mode);
            }
            println!("{page}");
        } else {
            if first {
                println!("Workspace {id}\nSession {sid}  {status}");
            }
            let mut table_rows = Vec::new();
            for row in items {
                let name = row["name"].as_str().unwrap_or("unknown");
                if opts.stat {
                    table_rows.push(vec![
                        name.chars().flat_map(|c| c.escape_debug()).collect(),
                        value_text(&row["success"]),
                        value_text(&row["failed"]),
                        value_text(&row["paths"]),
                        value_text(&row["written_bytes"]),
                        value_text(&row["agent_id"]),
                    ]);
                } else {
                    let path = row["path"].as_str().unwrap_or("?");
                    let to = row["new_path"]
                        .as_str()
                        .map(|p| format!(" -> {p}"))
                        .unwrap_or_default();
                    table_rows.push(vec![
                        row["time"].as_str().unwrap_or("?").to_owned(),
                        row["seq"].to_string(),
                        name.chars().flat_map(|c| c.escape_debug()).collect(),
                        row["op"].as_str().unwrap_or("?").to_owned(),
                        format!("{path}{to}")
                            .chars()
                            .flat_map(|c| c.escape_debug())
                            .collect::<String>(),
                        row["written_bytes"]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or("-".into()),
                        if row["result"] == "ok" {
                            "OK".to_owned()
                        } else {
                            format!("errno {}", row["errno"])
                        },
                    ]);
                }
            }
            if opts.stat {
                render_table(
                    &[
                        "AGENT",
                        "SUCCESS",
                        "FAILED",
                        "PATHS",
                        "WRITTEN_BYTES",
                        "AGENT_ID",
                    ],
                    &table_rows,
                    &[1, 2, 3, 4],
                );
            } else if let Some(widths) = watch_widths.as_ref() {
                if first {
                    println!("{}", table_line(&EVENT_HEADERS, widths, &[1, 5]));
                }
                for row in &table_rows {
                    watch_lines(row, widths, |line| println!("{line}"));
                }
            } else {
                render_table(&EVENT_HEADERS, &table_rows, &[1, 5]);
            }
            if opts.stat {
                println!(
                    "Recorded successful FUSE writes matching filters ({})",
                    mode.as_str().unwrap_or("mode unavailable")
                );
                let groups = [
                    ("attributed", &attribution.attributed),
                    ("unknown/writeback", &attribution.writeback),
                    ("unknown/other", &attribution.other_unknown),
                ]
                .map(|(name, count)| {
                    vec![
                        name.to_owned(),
                        count.requests.to_string(),
                        count.bytes.to_string(),
                    ]
                });
                render_table(&["GROUP", "REQUESTS", "BYTES"], &groups, &[1, 2]);
                if let Some(percent) = attribution.percent() {
                    println!("Attributed bytes: {percent:.2}%");
                } else {
                    println!("Attributed bytes: n/a");
                }
            }
            if gaps.len() != previous_gaps {
                eprintln!("Incomplete event history: {}", json!(gaps));
            }
            if more {
                println!("Continue with --after {next}");
            }
            if opts.watch && !running {
                println!("Session ended. Cursor {next}");
            }
        }
        io::stdout().flush()?;
        if !opts.watch || !running {
            break;
        }
        first = false;
        live_info = refresh(
            opts.db.as_deref().context("Watching requires a DB")?,
            &sid,
            &dir,
        )
        .with_context(|| format!("Watch disconnected. Last cursor {next}"))?;
    }
    Ok(())
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

fn render_table(headers: &[&str], rows: &[Vec<String>], right: &[usize]) {
    let mut widths = headers
        .iter()
        .map(|cell| UnicodeWidthStr::width(*cell))
        .collect::<Vec<_>>();
    for row in rows {
        for (index, value) in row.iter().enumerate().take(widths.len()) {
            widths[index] = widths[index].max(UnicodeWidthStr::width(value.as_str()));
        }
    }
    println!("{}", table_line(headers, &widths, right));
    for row in rows {
        let cells = row.iter().map(String::as_str).collect::<Vec<_>>();
        println!("{}", table_line(&cells, &widths, right));
    }
}

const EVENT_HEADERS: [&str; 7] = ["TIME", "SEQ", "AGENT", "OP", "PATH", "BYTES", "RESULT"];

fn table_line(row: &[&str], widths: &[usize], right: &[usize]) -> String {
    let mut line = String::new();
    for (i, cell) in row.iter().enumerate() {
        if i > 0 {
            line.push_str(" | ");
        }
        let padding = widths[i].saturating_sub(cell.width());
        if right.contains(&i) {
            line.extend(std::iter::repeat_n(' ', padding));
        }
        line.push_str(cell);
        if !right.contains(&i) && i + 1 < row.len() {
            line.extend(std::iter::repeat_n(' ', padding));
        }
    }
    line
}

// Freeze column boundaries even if the first poll returns no events.
fn watch_layout(columns: usize) -> [usize; 7] {
    let mut widths = match columns {
        0..=83 => [15, 4, 7, 8, 0, 6, 10],
        84..=89 => [20, 5, 7, 8, 0, 7, 10],
        90..=109 => [30, 5, 7, 8, 0, 7, 10],
        _ => [30, 7, 12, 9, 0, 8, 10],
    };
    let fixed = widths.iter().sum::<usize>() + 3 * (widths.len() - 1);
    widths[4] = columns.saturating_sub(fixed).clamp(4, 120);
    widths
}

fn watch_lines(row: &[String], widths: &[usize; 7], mut emit: impl FnMut(String)) {
    let mut rest: [&str; 7] = std::array::from_fn(|i| row[i].as_str());
    loop {
        let cells: [&str; 7] = std::array::from_fn(|i| {
            let text = rest[i];
            let mut width = 0;
            let mut end = text.len();
            for (pos, cluster) in text.grapheme_indices(true) {
                let next_width = width + cluster.width();
                if pos > 0 && next_width > widths[i] {
                    end = pos;
                    break;
                }
                width = next_width;
            }
            rest[i] = &text[end..];
            &text[..end]
        });
        emit(table_line(&cells, widths, &[1, 5]));
        if rest.iter().all(|s| s.is_empty()) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn watch_preserves_cells_and_display_columns_across_wraps() {
        let row = [
            "2026-12-17T07:58:56.791491138Z",
            "12345678",
            "终端代理-codex",
            "RENAME",
            "项目/👩‍💻/long-file-name→存档/备份脚本",
            "12345678",
            "errno 123",
        ]
        .map(str::to_owned);
        for columns in [80, 100, 120, 180] {
            let widths = watch_layout(columns);
            let separators = |line: &str| {
                line.match_indices('|')
                    .map(|(i, _)| line[..i].width())
                    .collect::<Vec<_>>()
            };
            let expected = separators(&table_line(&EVENT_HEADERS, &widths, &[1, 5]));
            let mut original: [String; 7] = Default::default();
            watch_lines(&row, &widths, |line| {
                assert!(line.width() <= columns);
                assert_eq!(separators(&line), expected);
                for (i, part) in line.split(" | ").enumerate() {
                    original[i].push_str(if [1, 5].contains(&i) {
                        part.trim_start()
                    } else {
                        part.trim_end()
                    });
                }
            });
            assert_eq!(original, row);
        }
    }

    #[test]
    fn shutdown_waits_for_the_watched_session_only() {
        let session = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("end.json"), b"{}").unwrap();
        assert!(!wait_for_end(session.path()));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                fs::write(session.path().join("end.json"), b"{}").unwrap();
            });
            assert!(wait_for_end(session.path()));
        });
    }

    #[test]
    fn incomplete_line_can_be_resumed_without_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("log.jsonl");
        fs::write(&file, b"{\"seq\":1}\n{\"seq\":3").unwrap();
        let mut reader = Reader::default();
        let mut gaps = vec![];
        let mut seen = vec![];
        reader
            .scan(tmp.path(), true, &mut gaps, |v, _| {
                seen.push(v["seq"].clone())
            })
            .unwrap();
        assert!(gaps.is_empty());
        fs::OpenOptions::new()
            .append(true)
            .open(file)
            .unwrap()
            .write_all(b"}\n")
            .unwrap();
        reader
            .scan(tmp.path(), false, &mut gaps, |v, _| {
                seen.push(v["seq"].clone())
            })
            .unwrap();
        assert_eq!(seen, vec![json!(1), json!(3)]);
        assert_eq!(gaps, vec![gap(2, 2, "missing")]);
    }
}
