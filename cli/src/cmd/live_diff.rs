//! Read-only snapshots from a local AgentFS process. No second database open.
use agentfs_sdk::{connection_pool::ConnectionPool, AgentFSOptions, S_IFDIR, S_IFMT};
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::HashMap,
    io::{self, IsTerminal, Write},
    os::unix::fs::MetadataExt,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};

type Reply = std::result::Result<(String, String), String>;

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

// An abstract Unix socket disappears automatically on exit, including SIGKILL.
// Use the actual file identity so agent IDs, symlinks and paths are equivalent.
fn address(db: &str) -> Result<String> {
    let meta = std::fs::metadata(db)?;
    Ok(format!(
        "\0agentfs.diff.v1.{}.{}.{}",
        uid(),
        meta.dev(),
        meta.ino()
    ))
}

pub(crate) fn serve(db: &str, base: &str, pool: ConnectionPool) {
    let bind = || -> Result<_> { Ok(UnixListener::bind(address(db)?)?) };
    let listener = match bind() {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("Warning: live diff unavailable for {db}: {err}");
            return;
        }
    };
    let base = base.to_owned();
    tokio::spawn(async move {
        // One snapshot per connection, no input or SQL from clients.
        while let Ok((mut stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|peer| peer.uid() == uid()) {
                continue;
            }
            let reply: Reply = snapshot(&pool, &base)
                .await
                .map(|text| (base.clone(), text))
                .map_err(|err| format!("{err:#}"));
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                let _ = timeout(Duration::from_secs(5), stream.write_all(&bytes)).await;
            }
        }
    });
}

// Collect only delta metadata in a single statement. Return the sole connection
// before walking paths, checking base files or waiting for a client.
async fn snapshot(pool: &ConnectionPool, base: &str) -> Result<String> {
    let mut children: HashMap<i64, Vec<(String, i64, u32)>> = HashMap::new();
    let mut deleted = Vec::new();
    {
        let conn = pool.get_connection().await?;
        let mut rows = conn
            .query(
                "SELECT d.parent_ino, d.name, d.ino, i.mode
               FROM fs_dentry d JOIN fs_inode i ON i.ino = d.ino
             UNION ALL SELECT -1, path, 0, 0 FROM fs_whiteout",
                (),
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let parent: i64 = row.get(0)?;
            let name: String = row.get(1)?;
            if parent == -1 {
                deleted.push(name);
            } else {
                let mode: i64 = row.get(3)?;
                children
                    .entry(parent)
                    .or_default()
                    .push((name, row.get(2)?, mode as u32));
            }
        }
    }
    let mut entries = Vec::new();
    let mut pending = vec![(1, String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        if let Some(group) = children.remove(&parent) {
            for (name, ino, mode) in group {
                let path = format!("{prefix}/{name}");
                if mode & S_IFMT == S_IFDIR {
                    pending.push((ino, path.clone()));
                }
                entries.push((path, mode));
            }
        }
    }
    Ok(super::fs::format_diff(base, entries, deleted))
}

async fn fetch(addr: &str) -> Result<Option<(String, String)>> {
    let mut stream = match UnixStream::connect(addr).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(
        stream.peer_cred()?.uid() == uid(),
        "Unexpected live diff server owner"
    );
    let mut data = Vec::new();
    stream.read_to_end(&mut data).await?;
    let reply: Reply = serde_json::from_slice(&data).context("Interrupted live diff response")?;
    Ok(Some(reply.map_err(anyhow::Error::msg)?))
}

pub async fn show(id: &str, watch: bool, seconds: u64) -> Result<()> {
    let db = AgentFSOptions::resolve(id)?.db_path()?;
    let addr = address(&db)?;
    let terminal = watch && io::stdout().is_terminal();
    let mut last = None;
    loop {
        let result = tokio::select! {
            result = timeout(Duration::from_secs(40), fetch(&addr)) => result.context("Live diff timed out")??,
            _ = tokio::signal::ctrl_c(), if watch => return Ok(()),
        };
        let Some((base, text)) = result else {
            if last.is_some() {
                eprintln!("Live session ended.");
                return Ok(());
            }
            bail!("No live overlay session for {db}. Start exec or mount with fix2 as the same user, or use 'agentfs diff' after closing the session.");
        };
        if terminal {
            print!("\x1b[2J\x1b[H");
            println!(
                "Live diff  {}  every {seconds}s  Ctrl+C to stop\nDB: {db}\nBase: {base}\n",
                chrono::Local::now().format("%H:%M:%S")
            );
        } else if last.is_none() {
            eprintln!("Using agent: {id}\nBase: {base}");
        }
        if terminal || last.as_ref() != Some(&text) {
            if watch && !terminal && last.is_some() {
                println!();
            }
            print!("{text}");
            io::stdout().flush()?;
        }
        if !watch {
            return Ok(());
        }
        last = Some(text);
        tokio::select! {
            _ = sleep(Duration::from_secs(seconds)) => {},
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}
