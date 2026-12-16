//! Compare the mounted workspace to one pinned commit. Read the object
//! database directly, without invoking Git commands, hooks, or the index.
use super::{
    read_node, selected, Against, Capture, ContentOptions, Fingerprint, Frame, Index, Node,
    FRAME_BUDGET, MAX_TEXT,
};
use anyhow::{bail, ensure, Context, Result};
use git2::{ErrorCode, ObjectType, Oid, Repository};
use std::{fs::File, path::Path};

pub(super) fn resolve(
    mount: &Path,
    base: &Path,
    index: &Index,
    opts: &ContentOptions,
    watch: bool,
) -> Result<Option<(Repository, Oid)>> {
    let explicit = opts.against == Some(Against::Head);
    if !explicit {
        if opts.against == Some(Against::Base)
            || !watch
            || opts.since_last
            || !(opts.stat || opts.patch)
        {
            return Ok(None);
        }
        // Only auto-switch for a repository initialized inside this overlay.
        // A project that was already a checkout keeps its original baseline.
        if !index.entries.iter().any(|(p, _, _)| p == "/.git/HEAD")
            || base.join(".git").symlink_metadata().is_ok()
        {
            return Ok(None);
        }
    }
    // When an existing checkout has untouched refs, read its object store
    // directly. Opening its base-only Git files via FUSE would copy them up
    // and pollute the delta index just by running the monitor.
    let affects_head = |p: &str| {
        matches!(
            p,
            "/.git" | "/.git/HEAD" | "/.git/packed-refs" | "/.git/refs"
        ) || p.starts_with("/.git/refs/")
    };
    let changed_refs = index
        .entries
        .iter()
        .any(|(p, _, mode)| mode & super::S_IFMT != super::S_IFDIR && affects_head(p))
        || index.deleted.iter().any(|p| affects_head(p));
    let dir = if explicit && !changed_refs && base.join(".git").symlink_metadata().is_ok() {
        base.join(".git")
    } else {
        mount.join(".git")
    };
    let valid = |p: &Path, directory: bool| {
        p.symlink_metadata()
            .is_ok_and(|m| if directory { m.is_dir() } else { m.is_file() })
    };
    if !valid(&dir, true)
        || !valid(&dir.join("HEAD"), false)
        || !valid(&dir.join("objects"), true)
        || !valid(&dir.join("refs"), true)
    {
        ensure!(!explicit, "--against head needs a Git repository with a .git directory at the live workspace root");
        return Ok(None);
    }
    let repo = Repository::open_bare(&dir)
        .context("Opening live .git directory (use --against base for the original directory)")?;
    let id = match repo.head() {
        Ok(reference) => reference.peel_to_commit()?.id(),
        Err(e) if e.code() == ErrorCode::UnbornBranch => {
            ensure!(
                !explicit,
                "Git HEAD has no commit yet. Use --against base or --since-last"
            );
            return Ok(None);
        }
        Err(e) => return Err(e).context("Resolving live Git HEAD"),
    };
    Ok(Some((repo, id)))
}

// A removed overlay-only file can vanish from both the delta and whiteout
// lists. Enumerate the committed paths too, so such deletions remain visible.
pub(super) fn compare(
    repo: &Repository,
    commit: Oid,
    base: &File,
    current: &mut Frame,
    opts: &ContentOptions,
) -> Result<Frame> {
    let mut pending = vec![(String::new(), repo.find_commit(commit)?.tree_id())];
    let mut tracked = std::collections::BTreeMap::new();
    while let Some((prefix, tree_id)) = pending.pop() {
        for entry in repo.find_tree(tree_id)?.iter() {
            let Some(name) = entry.name() else {
                continue;
            };
            ensure!(
                !matches!(name, "" | "." | ".." | ".git") && !name.contains('/'),
                "Invalid Git tree component"
            );
            let path = format!("{prefix}{name}");
            match entry.kind() {
                Some(ObjectType::Tree) => {
                    ensure!(path.len() < 4096, "Git tree path exceeds Linux path limit");
                    pending.push((format!("{path}/"), entry.id()));
                }
                Some(ObjectType::Blob) if selected(&path, opts) => {
                    let kind = if entry.filemode() == 0o120000 {
                        'l'
                    } else {
                        'f'
                    };
                    tracked.insert(path, (entry.id(), kind));
                }
                _ => (),
            }
        }
    }
    let db = repo.odb()?;
    let mut old_budget = FRAME_BUDGET;
    let mut new_budget = FRAME_BUDGET.saturating_sub(
        current
            .values()
            .flatten()
            .filter_map(|n| n.text.as_ref())
            .map(String::len)
            .sum(),
    );
    let mut before = Frame::new();
    for (path, (oid, kind)) in tracked {
        if !current.contains_key(&path) {
            // Avoid opening untouched working files through FUSE (copy-up).
            // An opaque/deleted parent hides any original children, too.
            let hidden = Path::new(&path)
                .ancestors()
                .skip(1)
                .filter_map(Path::to_str)
                .any(|p| {
                    current
                        .get(p)
                        .is_some_and(|entry| !matches!(entry, Some(n) if n.kind == 'd'))
                });
            let node = if hidden {
                None
            } else {
                read_node(base, &path, &mut new_budget, true)?
            };
            current.insert(path.clone(), node);
        }
        let digest = Fingerprint::Blob(oid);
        if current[&path]
            .as_ref()
            .is_some_and(|n| n.kind == kind && n.digest == digest)
        {
            current.remove(&path);
            continue;
        }
        let (size, ty) = db.read_header(oid)?;
        if ty != ObjectType::Blob {
            bail!("Expected a Git blob for {path:?}");
        }
        let text = if size <= MAX_TEXT.min(old_budget) {
            let mut data = Capture::default();
            data.push(repo.find_blob(oid)?.content(), old_budget);
            data.finish(kind, &mut old_budget).text
        } else {
            None
        };
        before.insert(
            path,
            Some(Node {
                kind,
                size: size as u64,
                digest,
                text,
            }),
        );
    }
    // Git does not track empty directories. Keep explicit absences for
    // untracked paths, so render() never mixes HEAD and base comparisons.
    current
        .retain(|path, node| before.contains_key(path) || matches!(node, Some(n) if n.kind != 'd'));
    for path in current.keys() {
        before.entry(path.clone()).or_insert(None);
    }
    Ok(before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::content_diff::{render, Layout};
    use std::fs;

    #[test]
    fn git_ids_match_for_chunked_binary_empty_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = File::open(tmp.path()).unwrap();
        let bytes = vec![42; MAX_TEXT + 1];
        fs::write(tmp.path().join("large"), &bytes).unwrap();
        fs::write(tmp.path().join("empty"), "").unwrap();
        std::os::unix::fs::symlink("nowhere", tmp.path().join("link")).unwrap();
        for (path, data) in [
            ("large", bytes.as_slice()),
            ("empty", b""),
            ("link", b"nowhere"),
        ] {
            let node = read_node(&root, path, &mut 10, true).unwrap().unwrap();
            assert_eq!(
                node.digest,
                Fingerprint::Blob(Oid::hash_object(ObjectType::Blob, data).unwrap())
            );
            if path == "large" {
                assert!(node.text.is_none());
            }
        }
    }

    #[test]
    fn existing_checkout_defaults_to_base_and_explicit_head_uses_unmodified_refs() {
        let base = tempfile::tempdir().unwrap();
        let mount = tempfile::tempdir().unwrap();
        let repo = Repository::init(base.path()).unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        let content = b"first\nsecond\n";
        builder
            .insert("tracked", repo.blob(content).unwrap(), 0o100644)
            .unwrap();
        builder
            .insert("gone", repo.blob(content).unwrap(), 0o100644)
            .unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.invalid").unwrap();
        let id = repo
            .commit(Some("HEAD"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        fs::write(base.path().join("tracked"), content).unwrap();
        let index = Index {
            entries: vec![],
            deleted: vec![],
        };
        let mut opts = ContentOptions {
            stat: true,
            ..Default::default()
        };
        assert!(resolve(mount.path(), base.path(), &index, &opts, true)
            .unwrap()
            .is_none());
        opts.against = Some(Against::Head);
        let (live, actual) = resolve(mount.path(), base.path(), &index, &opts, true)
            .unwrap()
            .unwrap();
        assert_eq!(actual, id);
        let root = File::open(base.path()).unwrap();
        let mut current = Frame::new();
        let before = compare(&live, id, &root, &mut current, &opts).unwrap();
        let report = render(&root, Some(&before), &current, &opts, Layout::Plain).unwrap();
        assert!(report.contains("D f /gone    13 -> 0 bytes    +0 -2"));
        assert!(!report.contains("tracked"));
        assert!(!mount.path().join(".git").exists());
    }
}
