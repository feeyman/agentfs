use agentfs_sdk::filesystem::{agentfs::AgentFSFile, AgentFS};
use agentfs_sdk::DEFAULT_FILE_MODE;

#[tokio::test]
async fn batch_order_and_rollback() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, b) = fs.create_file("/b", DEFAULT_FILE_MODE, 0, 0).await?;
    let x = a.as_agentfs_file().unwrap();
    let y = b.as_agentfs_file().unwrap();
    // Test-only constraint. Request two conflicts with the first chunk of a.
    let conn = fs.get_connection().await?;
    conn.execute("CREATE UNIQUE INDEX inject ON fs_data(chunk_index)", ())
        .await?;
    drop(conn);
    a.pwrite(0, b"old").await?;
    let old = b.fstat().await?;
    let outcomes =
        AgentFSFile::write_batch(&[(x, 0, b"changed"), (y, 0, b"conflict"), (x, 1, b"XY")]).await?;
    assert_eq!(
        outcomes.iter().map(Result::is_ok).collect::<Vec<_>>(),
        [true, false, true]
    );
    assert_eq!(a.pread(0, 100).await?, b"cXYnged");
    assert_eq!(a.fstat().await?.size, 7);
    let after = b.fstat().await?;
    assert_eq!(
        (after.size, after.mtime, after.mtime_nsec),
        (old.size, old.mtime, old.mtime_nsec)
    );
    assert!(b.pread(0, 100).await?.is_empty());
    let at = fs.chunk_size() as u64 - 1;
    let success = AgentFSFile::write_batch(&[
        (x, at, b"abcd"),
        (y, 2 * at + 2, b"other"),
        (x, at + 1, b"XY"),
    ])
    .await?;
    assert!(success.iter().all(Result::is_ok));
    assert_eq!(a.pread(at - 1, 10).await?, b"\0aXYd");
    assert_eq!(a.fstat().await?.size as u64, at + 4);
    assert_eq!(b.pread(2 * at + 2, 100).await?, b"other");
    let mut sparse = vec![0; (2 * at + 2) as usize];
    sparse.extend_from_slice(b"other");
    assert_eq!(fs.read_file("/b").await?.unwrap(), sparse);
    assert_eq!(fs.pread("/b", 2 * at, 10).await?.unwrap(), b"\0\0other");
    let other = AgentFS::new(dir.path().join("other").to_str().unwrap()).await?;
    let (_, c) = other.create_file("/c", DEFAULT_FILE_MODE, 0, 0).await?;
    assert!(AgentFSFile::write_batch(&[
        (x, 0, b"fail"),
        (c.as_agentfs_file().unwrap(), 0, b"bad")
    ])
    .await
    .is_err());
    assert_eq!(a.pread(0, 3).await?, b"cXY");
    assert_eq!(c.fstat().await?.size, 0);
    Ok(())
}

#[tokio::test]
async fn invalid_range_preserves_order_and_never_grows_file() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let x = a.as_agentfs_file().unwrap();
    for bad in 0..3 {
        let mut requests = [(x, 0, b"A".as_slice()), (x, 1, b"B"), (x, 2, b"C")];
        requests[bad].1 = u64::MAX;
        a.truncate(0).await?;
        let outcomes = AgentFSFile::write_batch(&requests).await?;
        assert_eq!(outcomes.len(), 3);
        for (i, result) in outcomes.iter().enumerate() {
            assert_eq!(result.is_err(), i == bad);
        }
        let expected: &[u8] = match bad {
            0 => b"\0BC",
            1 => b"A\0C",
            _ => b"AB",
        };
        assert_eq!(a.pread(0, 10).await?, expected);
        assert_eq!(a.fstat().await?.size as usize, expected.len());
    }
    Ok(())
}

#[tokio::test]
async fn complete_chunks_and_partial_edges_preserve_neighbors() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, b) = fs.create_file("/b", DEFAULT_FILE_MODE, 0, 0).await?;
    let size = fs.chunk_size();
    let mut expected = vec![0x5a; size * 23];
    a.pwrite(0, &expected).await?;
    for (i, (offset, len)) in [
        (0, 8 * size),
        (11, 18 * size + 13),
        (size * 2, 7 * size),
        (size * 3, 16 * size),
    ]
    .into_iter()
    .enumerate()
    {
        let bytes: Vec<u8> = (0..len).map(|j| (j / size + i * 17) as u8).collect();
        a.pwrite(offset as u64, &bytes).await?;
        expected[offset..offset + len].copy_from_slice(&bytes);
        b.pwrite(0, &bytes).await?;
        assert_eq!(a.pread(0, u64::MAX).await?, expected);
    }
    a.fsync().await?;
    assert_eq!(fs.read_file("/a").await?.unwrap(), expected);
    Ok(())
}

#[tokio::test]
async fn conflict_in_last_chunk_rolls_back_entire_write() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, b) = fs.create_file("/b", DEFAULT_FILE_MODE, 0, 0).await?;
    let size = fs.chunk_size();
    fs.get_connection()
        .await?
        .execute("CREATE UNIQUE INDEX inject ON fs_data(chunk_index)", ())
        .await?;
    b.pwrite((size * 15) as u64, b"reserved").await?;
    a.pwrite(0, b"original").await?;
    assert!(a.pwrite(0, &vec![9; size * 16]).await.is_err());
    assert_eq!(a.pread(0, u64::MAX).await?, b"original");
    a.truncate((size * 14) as u64).await?;
    assert_eq!(a.pread(8, u64::MAX).await?, vec![0; size * 14 - 8]);
    a.pwrite(0, &vec![7; size * 8]).await?;
    assert_eq!(a.pread(0, (size * 8) as u64).await?, vec![7; size * 8]);
    Ok(())
}

#[tokio::test]
async fn prepared_write_after_dropped_transaction_and_fsync() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    a.pwrite(0, b"first").await?;
    {
        let conn = fs.get_connection().await?;
        let txn = turso::transaction::Transaction::new_unchecked(
            &conn,
            turso::transaction::TransactionBehavior::Immediate,
        )
        .await?;
        txn.execute("DELETE FROM fs_data", ()).await?;
        // Turso defers rollback until the next connection operation.
    }
    a.pwrite(5, b"second").await?;
    a.fsync().await?;
    a.pwrite(11, b"third").await?;
    assert_eq!(a.pread(0, 100).await?, b"firstsecondthird");
    Ok(())
}

#[tokio::test]
async fn independent_full_chunks_reuse_statements_and_preserve_size() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let size = fs.chunk_size();
    let mut files = Vec::new();
    for i in 0..8 {
        let (_, file) = fs
            .create_file(&format!("/f{i}"), DEFAULT_FILE_MODE, 0, 0)
            .await?;
        file.pwrite((size * 9) as u64, b"tail").await?;
        files.push(file);
    }
    for n in (2..=8).chain((2..=8).rev()) {
        let blocks: Vec<_> = (0..n).map(|i| vec![(n * 10 + i) as u8; size]).collect();
        let requests: Vec<_> = files
            .iter()
            .zip(&blocks)
            .enumerate()
            .map(|(i, (file, data))| {
                (
                    file.as_agentfs_file().unwrap(),
                    (i * size) as u64,
                    data.as_slice(),
                )
            })
            .collect();
        let outcomes = AgentFSFile::write_batch(&requests).await?;
        assert_eq!(outcomes.len(), n);
        assert!(outcomes.iter().all(Result::is_ok));
        for (i, (file, data)) in files.iter().zip(&blocks).enumerate() {
            assert_eq!(file.pread((i * size) as u64, size as u64).await?, *data);
            assert_eq!(file.pread((9 * size) as u64, u64::MAX).await?, b"tail");
            assert_eq!(file.fstat().await?.size as usize, 9 * size + 4);
        }
    }
    let x = files[0].as_agentfs_file().unwrap();
    let first = vec![7; size];
    let last = vec![8; size];
    let outcomes = AgentFSFile::write_batch(&[(x, 0, &first), (x, 0, &last)]).await?;
    assert!(outcomes.iter().all(Result::is_ok));
    assert_eq!(files[0].pread(0, size as u64).await?, last);
    Ok(())
}

#[tokio::test]
async fn full_chunk_conflict_isolates_failed_inode() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, b) = fs.create_file("/b", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, c) = fs.create_file("/c", DEFAULT_FILE_MODE, 0, 0).await?;
    fs.get_connection()
        .await?
        .execute("CREATE UNIQUE INDEX inject ON fs_data(chunk_index)", ())
        .await?;
    let old = b.fstat().await?;
    let data = vec![3; fs.chunk_size()];
    let at = data.len() as u64;
    let outcomes = AgentFSFile::write_batch(&[
        (a.as_agentfs_file().unwrap(), 0, &data),
        (b.as_agentfs_file().unwrap(), 0, &data),
        (c.as_agentfs_file().unwrap(), at, &data),
    ])
    .await?;
    assert_eq!(
        outcomes.iter().map(Result::is_ok).collect::<Vec<_>>(),
        [true, false, true]
    );
    let after = b.fstat().await?;
    assert_eq!(
        (after.size, after.mtime, after.mtime_nsec),
        (old.size, old.mtime, old.mtime_nsec)
    );
    assert!(b.pread(0, at).await?.is_empty());
    assert_eq!(a.pread(0, u64::MAX).await?, data);
    assert_eq!(c.pread(0, at).await?, vec![0; data.len()]);
    assert_eq!(c.pread(at, u64::MAX).await?, data);
    Ok(())
}

#[tokio::test]
async fn metadata_conflict_rolls_back_grouped_data_before_replay() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let fs = AgentFS::new(dir.path().join("db").to_str().unwrap()).await?;
    let (_, a) = fs.create_file("/a", DEFAULT_FILE_MODE, 0, 0).await?;
    let (_, b) = fs.create_file("/b", DEFAULT_FILE_MODE, 0, 0).await?;
    // The second metadata update fails after both full chunks have been inserted.
    fs.get_connection()
        .await?
        .execute(
            "CREATE UNIQUE INDEX inject ON fs_inode(size) WHERE size > 0",
            (),
        )
        .await?;
    let data = vec![42; fs.chunk_size()];
    let x = a.as_agentfs_file().unwrap();
    let y = b.as_agentfs_file().unwrap();
    let outcomes = AgentFSFile::write_batch(&[(x, 0, &data), (y, 0, &data)]).await?;
    assert_eq!(
        outcomes.iter().map(Result::is_ok).collect::<Vec<_>>(),
        [true, false]
    );
    assert_eq!(a.pread(0, u64::MAX).await?, data);
    assert_eq!(b.fstat().await?.size, 0);
    let conn = fs.get_connection().await?;
    assert!(conn.is_autocommit()?);
    drop(conn);
    a.truncate((2 * data.len()) as u64).await?;
    b.truncate(data.len() as u64).await?;
    assert_eq!(b.pread(0, u64::MAX).await?, vec![0; data.len()]);
    let outcomes = AgentFSFile::write_batch(&[(y, 0, &data), (x, 0, &data)]).await?;
    assert!(outcomes.iter().all(Result::is_ok));
    assert_eq!(b.pread(0, u64::MAX).await?, data);
    Ok(())
}
