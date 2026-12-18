use super::*;
use agentfs_sdk::AgentFSOptions;
use anyhow::bail;
use std::{
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream as StdStream, process::ExitStatusExt},
    },
    process::{Command, Stdio},
};
use tokio::signal::unix::{signal, SignalKind};

pub(super) fn resolve(id: &str) -> Result<(PathBuf, Identity)> {
    let path = fs::canonicalize(AgentFSOptions::resolve(id)?.db_path()?)?;
    let identity = Identity::read(&path)?;
    Ok((path, identity))
}

pub(super) async fn connect(
    identity: Identity,
    name: Option<String>,
    events: bool,
) -> Result<UnixStream> {
    request(identity, name, events, None).await
}

pub(super) async fn request(
    identity: Identity,
    name: Option<String>,
    events: bool,
    policy: Option<events::policy::Command>,
) -> Result<UnixStream> {
    let session: Session =
        serde_json::from_slice(&fs::read(identity.record()?).context(INACTIVE)?)?;
    ensure!(
        session.version == VERSION,
        "Unsupported workspace protocol version {}",
        session.version
    );
    ensure!(session.identity == identity, "DB identity mismatch");
    ensure!(
        start_ticks(session.pid).context(INACTIVE)? == session.start_ticks,
        "Stale service PID. {INACTIVE}"
    );
    let mut socket = UnixStream::connect(identity.socket()?)
        .await
        .context(INACTIVE)?;
    let peer = socket.peer_cred()?;
    ensure!(
        peer.uid() == uid() && peer.pid() == Some(session.pid as i32),
        "Workspace user or service PID mismatch"
    );
    send(
        &mut socket,
        &Request {
            version: VERSION,
            identity,
            session_id: session.session_id,
            events,
            policy,
            name,
        },
    )
    .await?;
    Ok(socket)
}

async fn response(socket: &mut UnixStream) -> Result<Response> {
    match receive(socket)
        .await
        .context("Workspace unavailable or shutting down. Retry")?
    {
        Response::Error(message) => bail!("{message}"),
        other => Ok(other),
    }
}

pub fn agents(id: &str, format: &str) -> Result<()> {
    let (_, identity) = resolve(id).context(INACTIVE)?;
    let members = runtime()?.block_on(async {
        let mut socket = connect(identity, None, false).await?;
        match response(&mut socket).await? {
            Response::Agents(list) => Ok(list),
            _ => bail!("Expected workspace member list"),
        }
    })?;
    if format == "json" {
        println!("{}", serde_json::to_string(&members)?);
    } else {
        println!(
            "{:<36}  {:<16} {:>8} {:>8}  {:<8} STARTED",
            "AGENT ID", "NAME", "PID", "LAUNCHER", "STATUS"
        );
        for member in members {
            println!(
                "{}  {:<16} {:>8} {:>8}  {:<8} {}",
                member.agent_id,
                member.name,
                member.pid,
                member.launcher_pid,
                member.status,
                member.started_at
            );
        }
    }
    Ok(())
}

pub fn launch(
    id: String,
    name: Option<String>,
    command: PathBuf,
    args: Vec<String>,
    create: bool,
    event_config: EventConfig,
) -> ! {
    let result =
        runtime().and_then(|rt| rt.block_on(run(id, name, command, args, create, event_config)));
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::exit(1)
        }
    }
}

async fn run(
    id: String,
    name: Option<String>,
    command: PathBuf,
    args: Vec<String>,
    create: bool,
    event_config: EventConfig,
) -> Result<i32> {
    let (path, identity) = resolve(&id).context(INACTIVE)?;
    let name = name.unwrap_or_else(|| {
        command
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    validate_name(&name)?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut socket = if create {
        let (parent, child) = StdStream::pair()?;
        parent.set_nonblocking(true)?;
        let mut socket = UnixStream::from_std(parent)?;
        // The service owns a separate terminal session and outlives this launcher
        // if another member is still connected.
        Command::new(std::env::current_exe()?)
            .arg("workspace-service")
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        send(&mut socket, &(&path, identity, name, event_config)).await?;
        socket
    } else {
        connect(identity, Some(name), false).await?
    };
    let Response::Ready(session) = response(&mut socket).await? else {
        bail!("Expected workspace reservation")
    };
    ensure!(
        session.identity == identity && Identity::read(&path)? == identity,
        "DB identity changed before launch"
    );
    ensure!(
        Identity::read(&session.mountpoint)? == session.mount_identity,
        "Mount disappeared. Retry join"
    );
    if let Some(warning) = session.event_warning.as_ref() {
        eprintln!("Warning: event recording unavailable: {warning}");
    }
    let mut process = tokio::process::Command::new(&command);
    process
        .args(args)
        .current_dir(&session.mountpoint)
        .kill_on_drop(true);
    let launcher = std::process::id();
    use std::os::fd::AsRawFd;
    let control = socket.as_raw_fd();
    let barrier = session.events_v1;
    // SAFETY: only async-signal-safe Linux system calls between fork and exec.
    // A SIGKILL to the launcher must not leave a command using a detached mount.
    unsafe {
        process.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != launcher {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            // The socket is CLOEXEC. Register before exec so a short-lived
            // program cannot finish writing before its PID becomes visible.
            if barrier {
                let mut frame = [0xffu8; 8];
                frame[4..].copy_from_slice(&(libc::getpid() as u32).to_be_bytes());
                let mut ack = 0u8;
                let mut poll = libc::pollfd {
                    fd: control,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if libc::send(control, frame.as_ptr().cast(), 8, libc::MSG_NOSIGNAL) != 8
                    || libc::poll(&mut poll, 1, 10000) != 1
                    || libc::read(control, (&mut ack as *mut u8).cast(), 1) != 1
                    || ack != 1
                {
                    return Err(io::Error::from_raw_os_error(libc::ECONNABORTED));
                }
            }
            Ok(())
        });
    }
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(err) => {
            finish(&mut socket).await;
            return Err(err).with_context(|| format!("Failed to execute {}", command.display()));
        }
    };
    let pid = child.id().context("Missing command PID")?;
    if !barrier {
        send(&mut socket, &pid).await?;
    }
    let status = loop {
        let sig = tokio::select! {
            status = child.wait() => break status?,
            _ = interrupt.recv() => libc::SIGINT,
            _ = term.recv() => libc::SIGTERM,
            _ = hup.recv() => libc::SIGHUP,
            _ = socket.read_u8() => {
                let _ = child.kill().await;
                bail!("Workspace service disconnected");
            }
        };
        // The child is unreaped, so its PID cannot have been recycled.
        unsafe {
            libc::kill(pid as i32, sig);
        }
    };
    finish(&mut socket).await;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

async fn finish(socket: &mut UnixStream) {
    let _ = socket.shutdown().await;
    let _ = timeout(WAIT, socket.read_u8()).await;
}
