//! Engine probe for tests/test-checkpoint-consistency.py. Only open a fresh
//! scratch copy of the frozen pair, never the original workspace.
use anyhow::{ensure, Context, Result};
use std::{fs, io::Read, os::unix::fs::MetadataExt};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    fs::create_dir("probe")?;
    fs::copy("frozen.db", "probe/output.db")?;
    let bytes = fs::copy("frozen.db-wal", "probe/output.db-wal")?;
    // The test fixture has one WAL generation with no recycled frames. Treat
    // any unaccounted tail as inconclusive, even if the DB passes integrity_check.
    let mut header = [0; 32];
    fs::File::open("frozen.db-wal")?.read_exact(&mut header)?;
    let page_size = u32::from_be_bytes(header[8..12].try_into()?) as u64;
    ensure!(page_size.is_power_of_two() && (512..=65536).contains(&page_size));
    let frame_size = 24 + page_size;
    ensure!((bytes - 32) % frame_size == 0, "partial WAL frame");
    let frames = (bytes - 32) / frame_size;
    ensure!(frames > 0);
    let db = turso::Builder::new_local("probe/output.db").build().await?;
    let conn = db.connect()?;
    match conn.prepare("VACUUM INTO 'probe/vacuum.db'").await {
        Err(e) if e.to_string().contains("VACUUM not supported") => println!("{e}"),
        Err(e) => return Err(e.into()),
        Ok(_) => anyhow::bail!("Re-evaluate native VACUUM INTO support"),
    }
    for mode in ["FULL", "TRUNCATE"] {
        let mut rows = conn
            .query(&format!("PRAGMA wal_checkpoint({mode})"), ())
            .await?;
        let row = rows.next().await?.context("missing checkpoint result")?;
        let busy = row.get::<i64>(0)?;
        let log = row.get::<i64>(1)?;
        let copied = row.get::<i64>(2)?;
        let main = fs::metadata("probe/output.db")?;
        let wal = fs::metadata("probe/output.db-wal")?;
        println!(
            "{mode} busy={busy} log={log} copied={copied} db={} wal={} allocated={}",
            main.len(),
            wal.len(),
            (main.blocks() + wal.blocks()) * 512
        );
        ensure!(busy == 0 && log >= 0 && log == copied);
        if mode == "FULL" {
            ensure!(log as u64 == frames, "unaccounted WAL frames");
        } else {
            ensure!(wal.len() == 0);
        }
        ensure!(rows.next().await?.is_none());
    }
    let mut rows = conn.query("PRAGMA integrity_check", ()).await?;
    let status = rows
        .next()
        .await?
        .context("missing integrity result")?
        .get::<String>(0)?;
    ensure!(status == "ok" && rows.next().await?.is_none(), "{status}");
    Ok(())
}
