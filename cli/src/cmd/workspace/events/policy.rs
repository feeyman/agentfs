//! Per-mount write grants. The workspace service serializes management requests.
//! An admitted operation pins its revision through completion, including batching.
use super::*;
use parking_lot::Condvar;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Debug, clap::Args)]
pub struct PolicyArgs {
    /// Agent ID or overlay DB on a running --conflicts enforce mount
    db: String,
    #[command(subcommand)]
    action: Action,
}
#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Show current grants and online members
    Status,
    /// Validate a JSON grant file and show its effect
    Preview { file: PathBuf },
    /// Install the exact preview on the same session and revision
    Apply {
        file: PathBuf,
        #[arg(long)]
        confirm: String,
    },
    /// Restore the preceding grants, preserving the revision history
    Rollback {
        #[arg(long)]
        revision: u64,
    },
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub(in crate::cmd::workspace) struct Rules {
    grants: Vec<Grant>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Grant {
    agent_id: String,
    write: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(in crate::cmd::workspace) enum Command {
    Status,
    Preview(Rules),
    Apply(Rules, String),
    Rollback(u64),
}

pub fn policy(opts: PolicyArgs) -> Result<()> {
    let read = |file: PathBuf| -> Result<Rules> {
        let bytes = fs::read(&file).with_context(|| format!("Cannot read {}", file.display()))?;
        ensure!(bytes.len() <= 128 * 1024, "Policy exceeds 128 KiB");
        Ok(serde_json::from_slice(&bytes)?)
    };
    let cmd = match opts.action {
        Action::Status => Command::Status,
        Action::Preview { file } => Command::Preview(read(file)?),
        Action::Apply { file, confirm } => Command::Apply(read(file)?, confirm),
        Action::Rollback { revision } => Command::Rollback(revision),
    };
    let identity = client::resolve(&opts.db)?.1;
    let result = runtime()?.block_on(async {
        let mut socket = client::request(identity, None, false, Some(cmd)).await?;
        match receive(&mut socket).await? {
            Response::Policy(data) => Ok(data),
            Response::Error(e) => anyhow::bail!("{e}"),
            _ => anyhow::bail!("This mount does not support write policies"),
        }
    })?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn covers(prefix: &str, path: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

impl Rules {
    fn validate(&self, online: &BTreeMap<String, Member>) -> Result<()> {
        let mut members = std::collections::HashSet::new();
        let mut paths = Vec::new();
        for grant in &self.grants {
            ensure!(
                online
                    .values()
                    .any(|m| m.pid != 0 && m.agent_id == grant.agent_id),
                "Unknown or offline agent ID {}",
                grant.agent_id
            );
            ensure!(members.insert(&grant.agent_id), "Duplicate member grant");
            for path in &grant.write {
                ensure!(
                    path.len() <= 4096
                        && !path.chars().any(char::is_control)
                        && path.split('/').all(|s| !matches!(s, "" | "." | "..")),
                    "Invalid workspace-relative path {path:?}"
                );
                paths.push(path.as_str());
            }
        }
        // Sort by components so 'src-other' cannot hide an overlap with 'src/a'.
        paths.sort_unstable_by(|a, b| a.split('/').cmp(b.split('/')));
        for pair in paths.windows(2) {
            ensure!(
                !covers(pair[0], pair[1]),
                "Overlapping write grants {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
        Ok(())
    }

    fn paths(&self, id: &str) -> &[String] {
        self.grants
            .iter()
            .find(|g| g.agent_id == id)
            .map_or(&[], |g| &g.write)
    }
}

#[derive(Default)]
struct State {
    revision: u64,
    rules: Rules,
    previous: Option<Rules>,
    active: usize,
}

#[derive(Default)]
pub(crate) struct Policy {
    state: Mutex<State>,
    idle: Condvar,
}

pub(crate) struct Permit(Arc<Policy>);
impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.active -= 1;
        if state.active == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl Recorder {
    pub(in crate::cmd::workspace) fn manage(
        &self,
        cmd: Command,
        session: &str,
        online: &BTreeMap<String, Member>,
        pid: u32,
    ) -> Result<Value> {
        let policy = self
            .policy
            .as_ref()
            .context("Mount requires --conflicts enforce")?;
        if !matches!(cmd, Command::Status) {
            ensure!(
                matches!(self.identify(pid, false), Actor::Unknown(_, "unregistered")),
                "Use an independent host process to manage grants"
            );
        }
        let mut state = policy.state.lock();
        let preview = matches!(cmd, Command::Preview(_));
        let mut token = None;
        let proposed = match cmd {
            Command::Status => None,
            Command::Rollback(version) => {
                ensure!(state.revision == version, "Stale policy revision");
                Some(state.previous.clone().context("No previous policy")?)
            }
            Command::Preview(_) | Command::Apply(_, _) => {
                let (rules, confirm) = match cmd {
                    Command::Preview(r) => (r, None),
                    Command::Apply(r, c) => (r, Some(c)),
                    _ => unreachable!(),
                };
                rules.validate(online)?;
                let ids: Vec<_> = online
                    .values()
                    .filter(|m| m.pid != 0)
                    .map(|m| &m.agent_id)
                    .collect();
                let digest = format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&(session, state.revision, ids, &rules))?)
                );
                if let Some(c) = confirm {
                    ensure!(
                        c == digest,
                        "Preview changed. Preview again before applying"
                    );
                } else {
                    token = Some(digest);
                }
                Some(rules)
            }
        };
        let effective = proposed.as_ref().unwrap_or(&state.rules);
        let members: Vec<_> = online
            .values()
            .filter(|m| m.pid != 0)
            .map(|m| {
                json!({"agent_id":m.agent_id, "name":m.name,
                "before":state.rules.paths(&m.agent_id), "write":effective.paths(&m.agent_id)})
            })
            .collect();
        if let Some(rules) = proposed.filter(|_| !preview) {
            // Wait for admitted requests. Never hold the lock while they commit.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while state.active > 0 {
                ensure!(
                    !policy.idle.wait_until(&mut state, deadline).timed_out(),
                    "Busy write requests. Retry policy update"
                );
            }
            state.previous = Some(std::mem::replace(&mut state.rules, rules));
            state.revision += 1;
            self.log(json!({"kind":"policy","op":"PUBLISH","policy_revision":state.revision,"rules":state.rules}));
        }
        Ok(
            json!({"session_id":session,"revision":state.revision,"default":"read_only","members":members,"confirm":token,"can_rollback":state.previous.is_some()}),
        )
    }
}

impl Capture {
    // Check all known aliases. If a hard link has not been resolved by this
    // mount, no inference from the currently visible name is safe.
    fn paths(&self, ino: u64) -> Option<Vec<String>> {
        let obj = self.objects.get(&ino)?;
        if obj.names.is_empty() || obj.links > obj.names.len() {
            return None;
        }
        obj.names
            .iter()
            .map(|(parent, name)| self.child(*parent, name))
            .collect()
    }

    pub(crate) fn note_links(&mut self, ino: u64, links: u32, directory: bool) {
        if self.recorder.policy.is_some() && !directory {
            self.object(ino).links = links as usize;
        }
    }

    fn admit(
        &self,
        agent_id: Option<&str>,
        evidence: impl FnOnce() -> Value,
        op: &str,
        paths: Option<Vec<String>>,
    ) -> Result<Option<Permit>, ()> {
        let Some(policy) = &self.recorder.policy else {
            return Ok(None);
        };
        let mut state = policy.state.lock();
        let reason = match (agent_id, paths.as_deref()) {
            (None, _) => "unknown_member",
            (_, None) => "unresolved_path_or_alias",
            (Some(id), Some(names)) => {
                let allowed = state.rules.paths(id);
                if !names.is_empty()
                    && names
                        .iter()
                        .all(|p| allowed.iter().any(|prefix| covers(prefix, p)))
                {
                    state.active += 1;
                    return Ok(Some(Permit(policy.clone())));
                }
                if allowed.is_empty() {
                    "read_only"
                } else {
                    "outside_grant"
                }
            }
        };
        let mut row = evidence();
        row["kind"] = json!("file");
        row["op"] = json!(op);
        if row["path"].is_null() {
            row["path"] = json!(paths.as_ref().and_then(|p| p.first()));
        }
        row["checked_paths"] = json!(paths);
        row["policy_revision"] = json!(state.revision);
        row["policy_reason"] = json!(reason);
        row["result"] = json!("error");
        row["errno"] = json!(libc::EACCES);
        self.recorder.log(row);
        Err(())
    }

    pub(crate) fn allow_entry(
        &self,
        change: &Option<Change>,
        link: Option<u64>,
    ) -> Result<Option<Permit>, ()> {
        if self.recorder.policy.is_none() {
            return Ok(None);
        }
        let event = change.as_ref().ok_or(())?;
        let row = &event.row;
        let op = row["op"].as_str().ok_or(())?;
        let paths = (|| {
            let mut paths = vec![row["path"].as_str()?.to_owned()];
            if op == "RENAME" {
                paths.push(row["new_path"].as_str()?.to_owned());
            }
            if let Some(ino) = link {
                paths.extend(self.paths(ino)?);
            }
            if matches!(op, "UNLINK" | "RENAME") {
                // Unlinking or replacing an alias changes the inode's link count.
                for key in event.key.iter().chain(event.target.iter()) {
                    if let Some(&ino) = self.entries.get(key) {
                        for alias in self.paths(ino)? {
                            if !paths.contains(&alias) {
                                paths.push(alias);
                            }
                        }
                    }
                }
            }
            Some(paths)
        })();
        self.admit(row["agent_id"].as_str(), || row.clone(), op, paths)
    }

    pub(crate) fn allow_inode(&self, tid: u32, ino: u64, op: &str) -> Result<Option<Permit>, ()> {
        if self.recorder.policy.is_none() {
            return Ok(None);
        }
        let actor = self.recorder.identify(tid, false);
        self.admit(actor.id(), || json!(&actor), op, self.paths(ino))
    }

    pub(crate) fn allow_write(&self, event: &Option<WriteEvent>) -> Result<Option<Permit>, ()> {
        if self.recorder.policy.is_none() {
            return Ok(None);
        }
        let event = event.as_ref().ok_or(())?;
        self.admit(
            event.actor.id(),
            || {
                let mut actor = json!(&event.actor);
                actor["fh"] = json!(event.fh);
                actor["object_id"] = json!(&*event.object_id);
                actor["written_bytes"] = json!(0);
                actor
            },
            "WRITE",
            self.paths(event.inode),
        )
    }
}

impl Actor {
    fn id(&self) -> Option<&str> {
        match self {
            Actor::Member { member, .. } => Some(&member.member.agent_id),
            Actor::Unknown(..) => None,
        }
    }
}
