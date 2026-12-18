//! Read working files from the delta index and resolve untouched files in
//! the base directory directly so monitoring does not copy up their data.
mod head;
mod table;
mod viewer;
use super::live_diff::{self, Index, LiveIndex};
use super::workspace::events::PathAgents;
use crate::opts::{Against, ContentOptions};
use agentfs_sdk::{
    filesystem::AgentFS as Delta, AgentFSOptions, FileSystem, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{openat, readlinkat, statat, AtFlags, Mode, OFlags};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    path::Path,
    time::Duration,
};
use table::{Row, Screen};
use tokio::time::{sleep, timeout};

const CHUNK: usize = 128 * 1024;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const FRAME_BUDGET: usize = 64 * 1024 * 1024;

// Absence from the index means "use base". An explicit None is a whiteout.
type Frame = BTreeMap<String, Option<Node>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fingerprint {
    Content([u8; 32]),
    Blob(git2::Oid),
}

#[derive(Debug)]
struct Node {
    kind: char,
    size: u64,
    digest: Fingerprint,
    text: Option<String>,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        (self.kind, self.size, self.digest) == (other.kind, other.size, other.digest)
    }
}

#[derive(Default)]
struct Capture {
    hash: Sha256,
    blob: Option<sha1::Sha1>,
    bytes: Vec<u8>,
    size: u64,
}

impl Capture {
    // Compute the Git blob ID in the same bounded read, including for
    // binary/large files. No extra pass through the live mount is needed.
    fn git_blob(&mut self, size: u64) {
        self.blob = Some(sha1::Sha1::new().chain_update(format!("blob {size}\0")));
    }

    fn push(&mut self, data: &[u8], budget: usize) {
        if let Some(hash) = &mut self.blob {
            hash.update(data);
        } else {
            self.hash.update(data);
        }
        self.size += data.len() as u64;
        if self.size <= MAX_TEXT.min(budget) as u64 {
            self.bytes.extend_from_slice(data);
        } else {
            self.bytes.clear();
        }
    }

    fn finish(self, kind: char, budget: &mut usize) -> Node {
        let text = if self.bytes.len() as u64 == self.size
            && !self.bytes.iter().any(|b| matches!(b, 0 | 27))
        {
            String::from_utf8(self.bytes).ok()
        } else {
            None
        };
        if let Some(value) = &text {
            *budget -= value.len();
        }
        Node {
            kind,
            size: self.size,
            digest: match self.blob {
                Some(hash) => Fingerprint::Blob(
                    git2::Oid::from_bytes(&hash.finalize()).expect("SHA-1 object id"),
                ),
                None => Fingerprint::Content(self.hash.finalize().into()),
            },
            text,
        }
    }
}

fn selected(path: &str, opts: &ContentOptions) -> bool {
    let subtree = |filter: &String| Path::new(path).starts_with(filter);
    (opts.files.is_empty() || opts.files.iter().any(subtree))
        && !opts
            .excludes
            .iter()
            .any(|f| subtree(f) || (!f.contains('/') && path.split('/').any(|part| part == f)))
}

fn relative(path: &str) -> Result<&str> {
    let rel = path.strip_prefix('/').context("Malformed overlay path")?;
    ensure!(
        !rel.split('/').any(|part| matches!(part, "" | "." | "..")),
        "Invalid overlay path {path:?}"
    );
    Ok(rel)
}

// Anchor each lookup at a directory descriptor. Never traverse symlinks or
// read the contents of a symlink target, a FIFO, or a device.
fn read_at(root: &File, path: &str, budget: &mut usize, git: bool) -> io::Result<Node> {
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut parent = root.try_clone()?;
    let mut parts = path.rsplitn(2, '/');
    let name = parts.next().unwrap();
    if let Some(dirs) = parts.next() {
        for part in dirs.split('/') {
            parent = openat(
                &parent,
                part,
                flags | OFlags::PATH | OFlags::DIRECTORY,
                Mode::empty(),
            )?
            .into();
        }
    }
    let mode = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode;
    let mut data = Capture::default();
    let kind = match mode & S_IFMT {
        S_IFDIR => 'd',
        S_IFLNK => {
            let link = readlinkat(&parent, name, Vec::new())?;
            if git {
                data.git_blob(link.as_bytes().len() as u64);
            }
            data.push(link.as_bytes(), *budget);
            'l'
        }
        S_IFREG => {
            let file = File::from(openat(
                &parent,
                name,
                flags | OFlags::RDONLY | OFlags::NONBLOCK,
                Mode::empty(),
            )?);
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::Error::other("file type changed while reading"));
            }
            if git {
                data.git_blob(meta.len());
            }
            // Bound each read even if the writer keeps appending.
            let mut file = file.take(meta.len());
            let mut buf = vec![0; CHUNK.min(meta.len() as usize)];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                data.push(&buf[..n], *budget);
            }
            'f'
        }
        _ => '?',
    };
    Ok(data.finish(kind, budget))
}

fn disk(root: &File, rel: &str, budget: &mut usize) -> Result<Option<Node>> {
    read_node(root, rel, budget, false)
}

fn read_node(root: &File, rel: &str, budget: &mut usize, git: bool) -> Result<Option<Node>> {
    match read_at(root, rel, budget, git) {
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(None),
        result => result
            .map(Some)
            .with_context(|| format!("Cannot read {rel:?}")),
    }
}

async fn stored(fs: &Delta, ino: i64, mode: u32, budget: &mut usize) -> Result<Node> {
    let mut data = Capture::default();
    let kind = match mode & S_IFMT {
        S_IFDIR => 'd',
        S_IFLNK => {
            let target = FileSystem::readlink(fs, ino)
                .await?
                .context("Missing symlink")?;
            data.push(target.as_bytes(), *budget);
            'l'
        }
        S_IFREG => {
            let file = FileSystem::open(fs, ino, libc::O_RDONLY).await?;
            loop {
                let chunk = file.pread(data.size, CHUNK as u64).await?;
                if chunk.is_empty() {
                    break;
                }
                data.push(&chunk, *budget);
            }
            'f'
        }
        _ => '?',
    };
    Ok(data.finish(kind, budget))
}

enum Source<'a> {
    Mounted(File, bool),
    Offline(&'a Delta),
}

async fn capture(index: Index, source: Source<'_>, opts: &ContentOptions) -> Result<Frame> {
    let mut frame = Frame::new();
    let mut budget = FRAME_BUDGET;
    for path in index.deleted {
        let rel = relative(&path)?;
        if selected(rel, opts) {
            frame.insert(rel.to_owned(), None);
        }
    }
    for (path, ino, mode) in index.entries {
        let rel = relative(&path)?;
        if !selected(rel, opts) {
            continue;
        }
        let node = match &source {
            Source::Mounted(root, git) => read_node(root, rel, &mut budget, *git)?,
            Source::Offline(fs) => Some(
                stored(fs, ino, mode, &mut budget)
                    .await
                    .with_context(|| format!("Reading {rel:?}"))?,
            ),
        };
        frame.insert(rel.to_owned(), node);
    }
    Ok(frame)
}

fn escaped(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

enum Layout<'a> {
    Plain,
    Terminal,
    Table(Screen, Option<&'a PathAgents>),
}

fn render(
    base: &File,
    prev: Option<&Frame>,
    current: &Frame,
    opts: &ContentOptions,
    layout: Layout<'_>,
) -> Result<String> {
    let patch = opts.patch || (opts.since_last && !opts.stat && !opts.content);
    let mut rows = Vec::new();
    let mut stats = String::new();
    let mut body = String::new();
    let (mut files, mut added, mut deleted, mut opaque) = (0usize, 0usize, 0usize, 0usize);
    let paths: BTreeSet<_> = current
        .keys()
        .chain(prev.into_iter().flat_map(|f| f.keys()))
        .collect();
    for path in paths {
        let before = prev.and_then(|frame| frame.get(path));
        let after = current.get(path);
        let original = if before.is_none() || after.is_none() {
            let mut budget = MAX_TEXT;
            disk(base, path, &mut budget)?
        } else {
            None
        };
        let old = before.unwrap_or(&original).as_ref();
        let new = after.unwrap_or(&original).as_ref();
        if old == new {
            continue;
        }
        let status = match (old, new) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ => 'M',
        };
        let kind = new.or(old).unwrap().kind;
        let raw_path = path;
        let path = escaped(path);
        if !opts.stat && !patch {
            writeln!(body, "{status} {kind} /{path}")?;
            continue;
        }
        if old.into_iter().chain(new).all(|n| n.kind == 'd') {
            continue;
        }
        files += 1;
        let size = |node: Option<&Node>| node.map_or(0, |n| n.size);
        let (was, now) = (size(old), size(new));
        let label = |node: Option<&Node>, side| {
            if node.is_some() {
                format!("{side}/{path}")
            } else {
                "/dev/null".to_owned()
            }
        };
        let (a, b) = (label(old, 'a'), label(new, 'b'));
        let mut lines = None;
        let lhs = old.map_or(Some(""), |n| n.text.as_deref());
        let rhs = new.map_or(Some(""), |n| n.text.as_deref());
        if let (Some(left), Some(right)) = (lhs, rhs) {
            let diff = TextDiff::configure()
                .timeout(Duration::from_secs(1))
                .diff_lines(left, right);
            if opts.stat {
                let (mut ins, mut del) = (0, 0);
                for change in diff.iter_all_changes() {
                    match change.tag() {
                        ChangeTag::Insert => ins += 1,
                        ChangeTag::Delete => del += 1,
                        ChangeTag::Equal => (),
                    }
                }
                added += ins;
                deleted += del;
                lines = Some((ins, del));
            }
            if patch {
                if left != right {
                    if matches!(layout, Layout::Terminal) {
                        viewer::patch(&mut body, &diff, &a, &b)?;
                    } else {
                        write!(body, "{}", diff.unified_diff().header(&a, &b))?;
                    }
                } else {
                    writeln!(body, "{status} {kind} /{path} (empty file or type change)")?;
                }
            }
        } else {
            opaque += 1;
            if patch {
                writeln!(
                    body,
                    "Binary or large files {a} and {b} differ ({was} -> {now} bytes)"
                )?;
            }
        }
        if let Layout::Table(_, agents) = layout {
            let mut row = Row::new(status, path, now, lines);
            row.agent = agents.map(|index| index.label(raw_path));
            rows.push(row);
        } else if opts.stat {
            let counts = lines.map_or_else(|| "binary/large".into(), |(a, d)| format!("+{a} -{d}"));
            writeln!(
                stats,
                "{status} {kind} /{path}    {was} -> {now} bytes    {counts}"
            )?;
        }
    }
    if let Layout::Table(screen, _) = layout {
        if !rows.is_empty() {
            return Ok(table::format_table(screen, &mut rows, added, deleted));
        }
    }
    if opts.stat && files > 0 {
        writeln!(
            stats,
            "{files} file(s) changed, {added} insertion(s), {deleted} deletion(s), {opaque} binary/large"
        )?;
    }
    if stats.is_empty() && body.is_empty() {
        return Ok("No changes\n".into());
    }
    stats.push_str(&body);
    Ok(stats)
}

struct LiveFrame {
    base: String,
    current: Frame,
    head: Option<(git2::Oid, Frame)>,
}

async fn live_frame(addr: &str, opts: &ContentOptions, watch: bool) -> Result<Option<LiveFrame>> {
    let Some((base, mount, index)) = live_diff::fetch::<LiveIndex>(addr).await? else {
        return Ok(None);
    };
    let root =
        File::open(&mount).with_context(|| format!("Opening live mount {}", mount.display()))?;
    let repo = head::resolve(&mount, Path::new(&base), &index, opts, watch)?;
    let mut filters = opts.clone();
    if (repo.is_some() || (watch && opts.stat && !opts.patch)) && !opts.all {
        for internal in [".git", ".agentfs"] {
            if !opts
                .files
                .iter()
                .any(|path| path.split('/').any(|part| part == internal))
            {
                filters.excludes.push(internal.to_owned());
            }
        }
    }
    let mut current = capture(index, Source::Mounted(root, repo.is_some()), &filters).await?;
    let head = if let Some((repo, id)) = repo {
        let before = head::compare(&repo, id, &File::open(&base)?, &mut current, &filters)
            .context("Reading Git HEAD for live diff")?;
        Some((id, before))
    } else {
        None
    };
    Ok(Some(LiveFrame {
        base,
        current,
        head,
    }))
}

pub async fn show(
    id: &str,
    live: bool,
    watch: bool,
    seconds: u64,
    opts: ContentOptions,
) -> Result<()> {
    let options = AgentFSOptions::resolve(id)?;
    let tty = io::stdout().is_terminal();
    let single = || if tty { Layout::Terminal } else { Layout::Plain };
    if !live {
        let agent = super::init::open_agentfs(options).await?;
        let base = agent
            .is_overlay_enabled()
            .await?
            .context("Content diff requires an overlay")?;
        let index = live_diff::snapshot(&agent.fs.get_pool()).await?;
        let frame = capture(index, Source::Offline(&agent.fs), &opts).await?;
        eprintln!("Using agent: {id}\nBase: {base}");
        let report = render(&File::open(base)?, None, &frame, &opts, single())?;
        viewer::print_report(&report, &opts)?;
        return Ok(());
    }

    let compact = (watch || opts.by_agent) && opts.stat && !opts.patch;
    let mut agents = opts.by_agent.then(PathAgents::default);
    let db = options.db_path()?;
    let addr = live_diff::address(&db, 2)?;
    if watch && tty {
        return viewer::watch(&addr, &db, seconds, opts).await;
    }
    let mut previous = None;
    let mut last_output: Option<String> = None;
    let mut last_head = None;

    loop {
        let frame = tokio::select! {
            result = timeout(Duration::from_secs(40), live_frame(&addr, &opts, watch)) => result.context("Live content diff timed out")??,
            _ = tokio::signal::ctrl_c(), if watch => return Ok(()),
        };
        let Some(LiveFrame {
            base,
            current,
            head,
        }) = frame
        else {
            if last_output.is_some() {
                eprintln!("Live session ended.");
                return Ok(());
            }
            bail!("No live overlay session for {db}. Start exec or mount with fix3 or newer as the same user, or omit --live after exit.");
        };

        if let Some(index) = &mut agents {
            index.refresh(&db).await?;
        }
        let text = if opts.since_last && previous.is_none() {
            "Baseline captured. Waiting for changes...\n".to_owned()
        } else {
            render(
                &File::open(&base)?,
                head.as_ref().map(|(_, frame)| frame).or(previous.as_ref()),
                &current,
                &opts,
                if compact {
                    Layout::Table(Screen::current(), agents.as_ref())
                } else {
                    single()
                },
            )?
        };
        if opts.since_last {
            previous = Some(current);
        }
        let idle = text == "No changes\n";
        let commit = head.as_ref().map(|(id, _)| *id);
        if last_head != commit || (last_output.is_none() && !compact) {
            if let Some(commit) = commit {
                eprintln!("Using agent: {id}\nGit HEAD: {commit}");
            } else {
                eprintln!("Using agent: {id}\nBase: {base}");
            }
        }
        let changed = if opts.since_last {
            !idle
        } else {
            last_output.as_ref() != Some(&text) || last_head != commit
        };
        if changed {
            if watch && last_output.is_some() {
                println!();
            }
            viewer::print_report(&text, &opts)?;
        }
        last_output = Some(text);
        last_head = commit;
        io::stdout().flush()?;
        if !watch {
            return Ok(());
        }
        tokio::select! {
            _ = sleep(Duration::from_secs(seconds)) => {},
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_match_whole_components() {
        let opts = ContentOptions {
            files: vec!["src".into(), ".gitignore".into()],
            excludes: vec![".git".into(), "src/generated".into()],
            ..Default::default()
        };
        assert!(selected("src/main.rs", &opts));
        assert!(selected(".gitignore", &opts));
        assert!(!selected("src2/main.rs", &opts));
        assert!(!selected("src/repo/.git/config", &opts));
        assert!(!selected("src/generated/file", &opts));
        assert!(relative("/../file").is_err());
        assert!(relative("//etc/file").is_err());
    }

    #[test]
    fn hash_comparison_survives_text_limit_and_chunk_boundaries() {
        let capture = |chunks: &[&[u8]], mut budget| {
            let mut data = Capture::default();
            for chunk in chunks {
                data.push(chunk, budget);
            }
            data.finish('f', &mut budget)
        };
        let node = capture(&[b"abc", b"de"], 3);
        assert!(node.text.is_none());
        assert_eq!(node.size, 5);
        assert_eq!(node, capture(&[b"abcde"], 10));
        assert_ne!(node, capture(&[b"abcdf"], 3));
        assert!(capture(&[b"x\0y"], 10).text.is_none());
    }

    #[test]
    fn link_targets_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", dir.path().join("link")).unwrap();
        let root = File::open(dir.path()).unwrap();
        let mut budget = 20;
        let node = disk(&root, "link", &mut budget).unwrap().unwrap();
        assert_eq!(node.kind, 'l');
        assert_eq!(node.text.unwrap(), "/tmp");
        assert!(disk(&root, "link/child", &mut budget).unwrap().is_none());
    }
}
