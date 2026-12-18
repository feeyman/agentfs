use super::*;
use crate::{
    cmd::{MountArgs, MountBackend},
    fuser::{Filesystem, Session as FuseSession},
};
use std::{
    collections::BTreeMap,
    os::{
        fd::AsFd,
        linux::net::SocketAddrExt,
        unix::{
            fs::PermissionsExt,
            net::{SocketAddr, UnixListener as Lock, UnixStream as StdStream},
        },
    },
};
use tokio::{
    net::UnixListener,
    signal::unix::{signal, SignalKind},
    task::JoinSet,
};
use uuid::Uuid;

pub(crate) struct First {
    stream: StdStream,
    name: String,
    identity: Identity,
    pub(crate) session_id: String,
}

pub(crate) struct Claim {
    offline: bool,
    db: PathBuf,
    identity: Identity,
    record: PathBuf,
    socket: PathBuf,
    // Atomic even before DB open. The kernel releases it on SIGKILL.
    _lock: Lock,
}

impl Claim {
    pub(crate) fn acquire(path: &str, first: Option<&First>) -> Result<Self> {
        Self::reserve(Path::new(path), first, false)
    }

    pub(crate) fn offline(path: &Path) -> Result<Self> {
        Self::reserve(path, None, true)
    }

    fn reserve(path: &Path, first: Option<&First>, offline: bool) -> Result<Self> {
        let db = fs::canonicalize(path)?;
        let identity = Identity::read(&db)?;
        if let Some(first) = first {
            ensure!(
                identity == first.identity,
                "DB identity changed during startup"
            );
        }
        let address = SocketAddr::from_abstract_name(format!(
            "agentfs.workspace.{}.{}",
            uid(),
            identity.key()
        ))?;
        // Only a competing mount should suggest join. Keep unrelated bind errors intact.
        let occupied = || {
            if offline {
                return anyhow::anyhow!("DB is mounted or starting. Exit all members and unmount normally before checkpointing");
            }
            let command = first
                .and_then(|f| shlex::try_quote(&f.name).ok())
                .unwrap_or_else(|| "COMMAND".into());
            anyhow::anyhow!(
                "DB already mounted or starting: {}\ntips: agentfs join \"$DB\" {command}",
                db.display()
            )
        };
        let lock = match Lock::bind_addr(&address) {
            Ok(lock) => lock,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Err(occupied()),
            Err(e) => return Err(e).context("Failed to reserve workspace"),
        };
        let record = identity.record()?;
        let socket = identity.socket()?;
        if record.try_exists()? {
            let bytes = fs::read(&record)?;
            let old: Session = serde_json::from_slice(&bytes)?;
            ensure!(
                old.identity == identity && Uuid::parse_str(&old.session_id).is_ok(),
                "Invalid workspace registration"
            );
            // Never unlink a live instance, including one in another network namespace.
            let active = match start_ticks(old.pid) {
                Ok(ticks) => ticks == old.start_ticks,
                Err(e)
                    if e.downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    false
                }
                Err(e) => return Err(e).context("Could not verify previous service PID"),
            };
            if active {
                return Err(occupied());
            }
            ensure!(!offline, "Unclean workspace shutdown. Check the mount and reopen with agentfs exec, then exit normally before checkpointing");
            if old.managed && old.mountpoint == directory()?.join(format!("mnt-{}", old.session_id))
            {
                // A service killed with SIGKILL may leave a disconnected FUSE
                // endpoint. Never unmount a replacement or a user-specified path.
                // The kernel may cache getattr after service death. Compare
                // the recorded device against the mount table instead.
                let dev = old.mount_identity.dev;
                let device = format!("{}:{}", libc::major(dev), libc::minor(dev));
                let mounts = fs::read_to_string("/proc/self/mountinfo")?;
                if mounts.lines().any(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    fields.nth(2) == Some(device.as_str())
                        && fields.nth(1) == old.mountpoint.to_str()
                        && line.contains(" - fuse ")
                }) {
                    crate::mount::unmount(&old.mountpoint, MountBackend::Fuse, true)?;
                }
                if let Err(e) = fs::remove_dir(&old.mountpoint) {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(e).context("Could not remove stale managed mount");
                    }
                }
            }
            fs::remove_file(&record)?;
        }
        if !offline && socket.try_exists()? {
            fs::remove_file(&socket)?;
        }
        Ok(Self {
            offline,
            db,
            identity,
            record,
            socket,
            _lock: lock,
        })
    }

    pub(crate) fn serve(
        self,
        mut fuse: FuseSession<impl Filesystem + Send>,
        mountpoint: PathBuf,
        base: Option<String>,
        first: Option<First>,
        published: &std::sync::atomic::AtomicBool,
        session_id: String,
        recorder: events::Recorder,
    ) -> Result<()> {
        let pid = std::process::id();
        let mut unmount = fuse.unmount_callable();
        let control = runtime()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Keep the last member connection until FUSE and the DB have closed
        // and the registration has been removed. A following exec can start immediately.
        let last = std::thread::scope(|scope| -> Result<_> {
            let worker = scope.spawn(move || {
                let result = fuse.run();
                let _ = tx.send(());
                result
            });
            let result = control.block_on(async {
                let mut term = signal(SignalKind::terminate())?;
                let mut interrupt = signal(SignalKind::interrupt())?;
                let mut hup = signal(SignalKind::hangup())?;
                let info = Session {
                    version: VERSION,
                    session_id,
                    events_v1: true,
                    event_warning: recorder.warning.clone(),
                    identity: self.identity,
                    db: self.db.clone(),
                    base,
                    mount_identity: Identity::read(&mountpoint)?,
                    mountpoint: mountpoint.clone(),
                    managed: first.is_some(),
                    pid,
                    start_ticks: start_ticks(pid)?,
                };
                ensure!(
                    Identity::read(&self.db)? == self.identity,
                    "DB identity changed during mount"
                );
                let listener = UnixListener::bind(&self.socket)?;
                fs::set_permissions(&self.socket, fs::Permissions::from_mode(0o600))?;
                let tmp = self.record.with_extension("tmp");
                fs::write(&tmp, serde_json::to_vec(&info)?)?;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
                fs::rename(tmp, &self.record)?;
                published.store(true, std::sync::atomic::Ordering::Release);
                tokio::select! {
                    result = members(listener, info, first, recorder.clone()) => result,
                    _ = rx => Ok(None),
                    _ = term.recv() => Ok(None),
                    _ = interrupt.recv() => Ok(None),
                    _ = hup.recv() => Ok(None),
                }
            });
            // Drop aborted connections before unmount so launchers can stop
            // their children even on a manual shutdown.
            drop(control);
            unmount.unmount()?;
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("FUSE thread panicked"))??;
            result
        })?;
        drop(recorder);
        drop(self);
        drop(last);
        Ok(())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.offline {
            return;
        }
        // The exclusive kernel claim is still held during removal.
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_file(&self.record);
        let _ = fs::remove_file(self.record.with_extension("tmp"));
    }
}

// The private socketpair doubles as the first member connection. No polling
// window in which a launcher dying during startup can orphan the service.
pub fn service() -> Result<()> {
    rustix::process::setsid()?;
    let stream = StdStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    stream.set_nonblocking(true)?;
    let rt = runtime()?;
    let mut socket = rt.block_on(async { UnixStream::from_std(stream) })?;
    ensure!(
        socket.peer_cred()?.uid() == uid(),
        "Workspace user mismatch"
    );
    let (path, identity, name, event_config): (String, Identity, String, EventConfig) =
        rt.block_on(receive(&mut socket))?;
    let session_id = Uuid::new_v4().to_string();
    let mountpoint = directory()?.join(format!("mnt-{session_id}"));
    let first_stream = StdStream::from(socket.as_fd().try_clone_to_owned()?);
    fs::create_dir(&mountpoint)?;
    let result = super::super::mount::mount_fuse(
        MountArgs {
            id_or_path: path,
            event_config,
            mountpoint: mountpoint.clone(),
            auto_unmount: false,
            allow_other: false,
            allow_root: false,
            foreground: true,
            uid: None,
            gid: None,
            backend: MountBackend::Fuse,
        },
        Some(First {
            stream: first_stream,
            name,
            identity,
            session_id,
        }),
    );
    let _ = fs::remove_dir(&mountpoint);
    if let Err(e) = &result {
        let _ = rt.block_on(send(&mut socket, &Response::Error(format!("{e:#}"))));
    }
    result
}

enum Event {
    Request(UnixStream, Request),
    Started(UnixStream, String, u32, bool),
    Left(UnixStream, String),
    Done,
}

fn check(request: &Request, session: &Session) -> Result<()> {
    ensure!(
        request.version == VERSION,
        "Unsupported workspace protocol version {}",
        request.version
    );
    ensure!(
        request.session_id == session.session_id,
        "Stale workspace session. Retry join"
    );
    ensure!(
        request.identity == session.identity && Identity::read(&session.db)? == session.identity,
        "DB identity mismatch"
    );
    if let Some(name) = &request.name {
        validate_name(name)?;
    }
    Ok(())
}

async fn accept(mut stream: UnixStream, session: Session) -> Event {
    let request = async {
        ensure!(
            stream.peer_cred()?.uid() == uid(),
            "Workspace user mismatch"
        );
        let request: Request = receive(&mut stream).await?;
        check(&request, &session)?;
        Ok::<_, anyhow::Error>(request)
    }
    .await;
    match request {
        Ok(request) => Event::Request(stream, request),
        Err(e) => {
            let _ = send(&mut stream, &Response::Error(e.to_string())).await;
            Event::Done
        }
    }
}

// Only this loop changes membership. Pending commands reserve their names
// before spawn, so a concurrent final disconnect cannot detach their mount.
async fn members(
    listener: UnixListener,
    session: Session,
    first: Option<First>,
    recorder: events::Recorder,
) -> Result<Option<UnixStream>> {
    let mut tasks = JoinSet::new();
    let mut online = BTreeMap::<String, Member>::new();
    let mut starting = first.is_some();
    if let Some(first) = first {
        let stream = UnixStream::from_std(first.stream)?;
        let request = Request {
            version: VERSION,
            session_id: session.session_id.clone(),
            identity: first.identity,
            name: Some(first.name),
            events: false,
            policy: None,
        };
        check(&request, &session)?;
        tasks.spawn(async { Event::Request(stream, request) });
    }
    loop {
        let event = tokio::select! {
            connection = listener.accept(), if !starting => {
                tasks.spawn(accept(connection?.0, session.clone()));
                continue;
            }
            event = tasks.join_next(), if !tasks.is_empty() => event.context("Workspace task missing")??,
        };
        match event {
            Event::Request(mut stream, request) => {
                if let Some(cmd) = request.policy {
                    let response = match stream
                        .peer_cred()
                        .ok()
                        .and_then(|peer| peer.pid())
                        .context("Missing manager PID")
                        .and_then(|pid| {
                            recorder.manage(cmd, &session.session_id, &online, pid as u32)
                        }) {
                        Ok(data) => Response::Policy(data),
                        Err(e) => Response::Error(format!("{e:#}")),
                    };
                    tasks.spawn(async move {
                        let _ = send(&mut stream, &response).await;
                        Event::Done
                    });
                    continue;
                }
                if request.events {
                    let status = Response::Events(recorder.status());
                    tasks.spawn(async move {
                        let _ = send(&mut stream, &status).await;
                        Event::Done
                    });
                    continue;
                }
                let Some(name) = request.name else {
                    let list =
                        Response::Agents(online.values().filter(|m| m.pid != 0).cloned().collect());
                    tasks.spawn(async move {
                        let _ = send(&mut stream, &list).await;
                        Event::Done
                    });
                    continue;
                };
                if online.contains_key(&name) {
                    tasks.spawn(async move {
                        let _ = send(
                            &mut stream,
                            &Response::Error(format!("Agent name already in use: {name}")),
                        )
                        .await;
                        Event::Done
                    });
                    continue;
                }
                let peer = stream.peer_cred()?;
                ensure!(peer.uid() == uid(), "Workspace user mismatch");
                online.insert(
                    name.clone(),
                    Member {
                        agent_id: Uuid::new_v4().to_string(),
                        name: name.clone(),
                        launcher_pid: peer.pid().context("Missing launcher PID")? as u32,
                        pid: 0,
                        started_at: chrono::Utc::now().to_rfc3339(),
                        status: "online".into(),
                    },
                );
                let ready = Response::Ready(session.clone());
                tasks.spawn(async move {
                    if send(&mut stream, &ready).await.is_ok() {
                        if let Ok(Ok((pid, ack))) = timeout(WAIT, registration(&mut stream)).await {
                            if pid > 0 {
                                return Event::Started(stream, name, pid, ack);
                            }
                        }
                    }
                    Event::Left(stream, name)
                });
            }
            Event::Started(mut stream, name, pid, ack) => {
                starting = false;
                let member = online.get_mut(&name).context("Lost member reservation")?;
                member.pid = pid;
                let registered = recorder.online(member);
                tasks.spawn(async move {
                    if ack && (!registered || stream.write_u8(1).await.is_err()) {
                        return Event::Left(stream, name);
                    }
                    let _ = stream.read_u8().await;
                    Event::Left(stream, name)
                });
            }
            Event::Left(mut stream, name) => {
                if let Some(m) = online.remove(&name) {
                    recorder.offline(&m);
                }
                if session.managed && online.is_empty() {
                    return Ok(Some(stream));
                }
                let _ = stream.shutdown().await;
            }
            Event::Done => {}
        }
    }
}

// Fix7 clients send a length-prefixed JSON PID after spawn. The reserved
// length distinguishes a fixed-size pre-exec frame, which requires an ACK.
async fn registration(stream: &mut UnixStream) -> Result<(u32, bool)> {
    let size = stream.read_u32().await?;
    if size == u32::MAX {
        return Ok((stream.read_u32().await?, true));
    }
    ensure!(size <= 10, "invalid PID length");
    let mut data = vec![0; size as usize];
    stream.read_exact(&mut data).await?;
    Ok((serde_json::from_slice(&data)?, false))
}
