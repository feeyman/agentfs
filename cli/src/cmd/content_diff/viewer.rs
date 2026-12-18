//! Terminal presentation. Redirected output always uses the original unified diff.
use super::{
    live_frame, render,
    table::{shorten, Screen},
    Frame, Layout, PathAgents,
};
use crate::opts::ContentOptions;
use anyhow::{bail, Context, Result};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use similar::{ChangeTag, TextDiff};
use std::{
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::OpenOptionsExt,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    signal::unix::{signal, SignalKind},
    time::{sleep_until, timeout, Instant},
};
use unicode_width::UnicodeWidthChar;

// Use real change tags, so a deleted line beginning with "-- " cannot be
// mistaken for the "---" file header. Numbers refer to the old/new file.
pub(super) fn patch<'a>(
    out: &mut String,
    diff: &TextDiff<'a, 'a, '_, str>,
    a: &str,
    b: &str,
) -> std::fmt::Result {
    writeln!(out, "--- {a}\n+++ {b}")?;
    for hunk in diff.unified_diff().iter_hunks() {
        writeln!(out, "{}", hunk.header())?;
        for change in hunk.iter_changes() {
            let (mark, index) = match change.tag() {
                ChangeTag::Delete => ("- DEL", change.old_index()),
                ChangeTag::Insert => ("+ ADD", change.new_index()),
                ChangeTag::Equal => ("     ", change.new_index()),
            };
            write!(out, "{mark} {:>5} │ ", index.unwrap() + 1)?;
            let value = change.value().strip_suffix('\n').unwrap_or(change.value());
            for ch in value.strip_suffix('\r').unwrap_or(value).chars() {
                match ch {
                    '\t' => out.push_str("    "),
                    c if c.is_control() => out.extend(c.escape_default()),
                    c => out.push(c),
                }
            }
            out.push('\n');
            if change.missing_newline() {
                writeln!(out, "\\ No newline at end of file")?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Style {
    color: bool,
    strike: bool,
}

impl Style {
    fn new(opts: &ContentOptions) -> Self {
        Self {
            color: std::env::var_os("NO_COLOR").is_none()
                && std::env::var("TERM").as_deref() != Ok("dumb"),
            strike: !opts.no_strike,
        }
    }

    fn line(self, out: &mut String, line: &str) {
        if !self.color {
            out.push_str(line);
            return;
        }
        let code = if line.starts_with("- DEL") {
            // Keep the marker and line number legible even on dense fonts.
            let Some((prefix, text)) = line.split_once(" │ ") else {
                out.push_str(line);
                return;
            };
            let effect = if self.strike { "9;91" } else { "91" };
            write!(out, "\x1b[1;91m{prefix} │ \x1b[0;{effect}m{text}\x1b[0m").unwrap();
            return;
        } else if line.starts_with("+ ADD") || line.starts_with("A ") {
            "1;92"
        } else if line.starts_with("D ") {
            "1;91"
        } else if line.starts_with("M ") {
            "1;93"
        } else if line.starts_with("@@") {
            "36"
        } else if line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("STATUS ")
        {
            "1;96"
        } else {
            out.push_str(line);
            return;
        };
        write!(out, "\x1b[{code}m{line}\x1b[0m").unwrap();
    }
}

pub(super) fn print_report(text: &str, opts: &ContentOptions) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    if !stdout.is_terminal() {
        return stdout.write_all(text.as_bytes());
    }
    let style = Style::new(opts);
    let mut buf = String::new();
    for line in text.lines() {
        buf.clear();
        style.line(&mut buf, line);
        writeln!(stdout, "{buf}")?;
    }
    Ok(())
}

// Store a single contiguous buffer plus offsets. Repainting a page never
// reopens the database, rereads files, or scans all preceding lines.
#[derive(Default)]
struct Page {
    header: String,
    summary: String,
    text: String,
    offsets: Vec<usize>,
    files: Vec<(usize, String)>,
    compact: bool,
}

impl Page {
    fn new(report: &str, table: bool, width: usize) -> Self {
        let mut page = Self {
            compact: table,
            ..Self::default()
        };
        let mut lines = report.lines();
        if table && (report.starts_with("STATUS ") || report.starts_with("S ")) {
            page.header = format!("{}\n{}\n", lines.next().unwrap(), lines.next().unwrap());
            page.summary = lines.next_back().unwrap().to_owned();
            lines.next_back(); // blank line before the summary
        }
        let mut lines = lines.peekable();
        while let Some(line) = lines.next() {
            if !table {
                // A new file uses /dev/null as its old name. Track original
                // (unwrapped) headers to identify the file at the top of any page.
                let name = if line == "--- /dev/null" {
                    lines.peek().and_then(|n| n.strip_prefix("+++ b/"))
                } else {
                    line.strip_prefix("--- a/")
                };
                if let Some(name) = name {
                    page.files.push((page.offsets.len(), name.to_owned()));
                } else if line.starts_with("Binary or large files ")
                    || (line.ends_with(" (empty file or type change)") && !line.contains(" │ "))
                {
                    page.files.push((page.offsets.len(), line.to_owned()));
                }
            }
            // Repeat the change gutter on wrapped lines, including when
            // scrolling starts in the middle of a long deleted line.
            let gutter = if line.starts_with("- DEL")
                || line.starts_with("+ ADD")
                || line.starts_with("     ")
            {
                line.find(" │ ").map_or("", |i| &line[..i + " │ ".len()])
            } else {
                ""
            };
            let indent = gutter.chars().count();
            let mut cells = 0;
            page.offsets.push(page.text.len());
            for c in line.chars() {
                let n = c.width().unwrap_or(0);
                if cells + n > width && cells > 0 {
                    page.offsets.push(page.text.len());
                    cells = 0;
                    if indent + n <= width {
                        page.text.push_str(gutter);
                        cells = indent;
                    }
                }
                page.text.push(c);
                cells += n;
            }
        }
        page.offsets.push(page.text.len());
        page
    }

    fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }
    fn table(&self) -> bool {
        !self.header.is_empty()
    }
    fn capacity(&self, screen: Screen) -> usize {
        // Title, blank line, help bar; table additionally pins headings and totals.
        screen
            .rows
            .saturating_sub(if self.table() { 7 } else { 3 })
            .max(1)
    }

    fn draw(&self, screen: Screen, state: &mut State, title: &str, style: Style) -> io::Result<()> {
        let count = self.len();
        let cap = self.capacity(screen);
        state.top = state.top.min(count.saturating_sub(1));
        let start = state.top;
        let end = (start + cap).min(count);
        let unit = if self.table() { "Files" } else { "Rows" };
        let position = format!("{unit} {}-{end}/{count}", (start + 1).min(count));
        let toggle = if self.compact { "p patch" } else { "p stat" };
        let jump = if self.files.len() > 1 {
            "  n/N file"
        } else {
            ""
        };
        let pause = if state.paused {
            "Space resume"
        } else {
            "Space pause"
        };
        let help = format!("{position}  PgUp/Dn  ↑↓  g/G{jump}  {toggle}  {pause}  q quit");
        let help = if help.chars().count() > screen.cols {
            format!("{position}  b/f  p  q")
        } else {
            help
        };
        let title = if state.paused {
            format!("[PAUSED] {title}")
        } else {
            title.to_owned()
        };
        let mut out = format!("\x1b[2J\x1b[H{}\n", shorten(&title, screen.cols));
        let idx = self.files.partition_point(|(row, _)| *row <= start);
        if idx > 0 && self.files[idx - 1].0 < start {
            let label = format!("File {idx}/{}  {}", self.files.len(), self.files[idx - 1].1);
            out.push_str(&shorten(&label, screen.cols));
        }
        out.push('\n');
        if screen.rows < (if self.table() { 8 } else { 4 }) || screen.cols < 16 {
            out = format!(
                "\x1b[2J\x1b[H{}",
                shorten("Resize terminal or q to quit", screen.cols)
            );
        } else {
            out.push_str(&self.header);
            for i in start..end {
                style.line(&mut out, &self.text[self.offsets[i]..self.offsets[i + 1]]);
                out.push('\n');
            }
            if self.table() {
                writeln!(out, "\n{}", self.summary).unwrap();
            }
            // Leave the last row unterminated to avoid scrolling the title off-screen.
            out.push_str(&shorten(&help, screen.cols));
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(out.as_bytes())?;
        stdout.flush()
    }
}

// A separate open file description keeps O_NONBLOCK off the caller's stdin.
// Only take over keyboard input in a foreground interactive terminal.
struct Keyboard {
    input: AsyncFd<File>,
    original: Termios,
}

impl Keyboard {
    fn open() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/proc/self/fd/0")?;
        let foreground = termios::tcgetpgrp(&file);
        if foreground.is_ok_and(|p| p != rustix::process::getpgrp()) {
            return Err(io::Error::other("not foreground"));
        }
        let input = AsyncFd::new(file)?;
        let original = termios::tcgetattr(input.get_ref())?;
        let mut mode = original.clone();
        mode.local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO);
        // Preserve Ctrl+C during a slow fetch on a controlling terminal.
        // Standalone PTYs lack a foreground process group, so read it as a key.
        if foreground.is_err() {
            mode.local_modes.remove(LocalModes::ISIG);
        }
        mode.special_codes[SpecialCodeIndex::VSUSP] = 0;
        mode.special_codes[SpecialCodeIndex::VQUIT] = 0;
        mode.special_codes[SpecialCodeIndex::VMIN] = 1;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(input.get_ref(), OptionalActions::Now, &mode)?;
        Ok(Self { input, original })
    }

    async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.input
            .async_io(tokio::io::Interest::READABLE, |mut file| file.read(buf))
            .await
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(self.input.get_ref(), OptionalActions::Now, &self.original);
        let _ = writeln!(io::stdout());
    }
}

#[derive(Default)]
struct State {
    top: usize,
    alternate: bool,
    saved: usize,
    paused: bool,
    escape: Vec<u8>,
}

impl State {
    // Escape sequences can be split across reads over an SSH connection.
    fn key(&mut self, byte: u8, cap: usize, page: &Page) -> bool {
        let count = page.len();
        if matches!(byte, b'q' | 3 | 4 | 28) {
            return false;
        }
        if byte == 27 {
            self.escape.clear();
            self.escape.push(byte);
            return true;
        }
        let key = if self.escape.is_empty() {
            byte
        } else {
            self.escape.push(byte);
            if self.escape.len() == 2 && matches!(byte, b'[' | b'O')
                || byte.is_ascii_digit() && self.escape.len() < 6
            {
                return true;
            }
            let mapped = match self.escape.as_slice() {
                b"\x1b[A" | b"\x1bOA" => b'k',
                b"\x1b[B" | b"\x1bOB" => b'j',
                b"\x1b[5~" => b'b',
                b"\x1b[6~" => b'f',
                b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" => b'g',
                b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" => b'G',
                _ => 0,
            };
            self.escape.clear();
            mapped
        };
        match key {
            b'f' => {
                if self.top + cap < count {
                    self.top += cap;
                }
            }
            b'b' => self.top = self.top.saturating_sub(cap),
            b'j' | b'\n' => {
                if self.top + cap < count {
                    self.top += 1;
                }
            }
            b'k' => self.top = self.top.saturating_sub(1),
            b'n' | b'N' => {
                let next = page.files.partition_point(|(row, _)| *row <= self.top);
                let i = if key == b'n' {
                    next
                } else {
                    next.saturating_sub(2)
                };
                if let Some((start, _)) = page.files.get(i) {
                    self.top = *start;
                }
            }
            b'g' => self.top = 0,
            b'G' => self.top = count.saturating_sub(cap),
            b' ' => self.paused = !self.paused,
            b'p' => {
                self.alternate = !self.alternate;
                std::mem::swap(&mut self.top, &mut self.saved);
            }
            _ => (),
        }
        true
    }
}

// Keep the pair that produced the visible changes. Switching from stats to
// patch while paused or idle must not take another sample or reset --since-last.
struct Sample {
    base: File,
    before: Option<Arc<Frame>>,
    after: Arc<Frame>,
    time: String,
    head: Option<git2::Oid>,
}

impl Sample {
    fn report(
        &self,
        opts: &ContentOptions,
        alternate: bool,
        screen: Screen,
        agents: Option<&PathAgents>,
    ) -> Result<(String, bool)> {
        if opts.since_last && self.before.is_none() {
            return Ok(("Baseline captured. Waiting for changes...\n".into(), false));
        }
        let mut mode = opts.clone();
        if alternate {
            mode.patch = opts.stat && !opts.patch;
            mode.stat = !mode.patch;
        }
        let compact = mode.stat && !mode.patch;
        let layout = if compact {
            Layout::Table(screen, agents)
        } else {
            Layout::Terminal
        };
        Ok((
            render(
                &self.base,
                self.before.as_deref(),
                &self.after,
                &mode,
                layout,
            )?,
            compact,
        ))
    }
}

fn dimensions() -> Screen {
    let screen = Screen::current();
    if screen.rows == usize::MAX || screen.rows == 0 || screen.cols == 0 {
        Screen { rows: 24, cols: 80 }
    } else {
        screen
    }
}

pub(super) async fn watch(addr: &str, db: &str, seconds: u64, opts: ContentOptions) -> Result<()> {
    let mut resize = signal(SignalKind::window_change())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let keyboard = if io::stdin().is_terminal() {
        Keyboard::open().ok()
    } else {
        None
    };
    let style = Style::new(&opts);
    let mut state = State::default();
    let mut screen = dimensions();
    let mut page = Page::default();
    let mut previous = None;
    let mut agents = opts.by_agent.then(PathAgents::default);
    let mut visible: Option<Sample> = None;
    let mut next = Instant::now();
    let mut input = [0; 128];
    let mut now = String::new();
    loop {
        let mut rebuild = false;
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = term.recv() => break,
            _ = hangup.recv() => break,
            _ = resize.recv() => {
                screen = dimensions();
                rebuild = true;
            }
            read = async { keyboard.as_ref().unwrap().read(&mut input).await }, if keyboard.is_some() => {
                let n = read?;
                if n == 0 { break; }
                let old_view = state.alternate;
                let paused = state.paused;
                for &key in &input[..n] {
                    if !state.key(key, page.capacity(screen), &page) { return Ok(()); }
                }
                if visible.is_none() { state.paused = false; }
                if paused && !state.paused { next = Instant::now(); }
                rebuild = old_view != state.alternate;
            }
            _ = sleep_until(next), if !state.paused => {
                let frame = tokio::select! {
                    result = timeout(Duration::from_secs(40), live_frame(addr, &opts, true)) => result.context("Live content diff timed out")??,
                    _ = interrupt.recv() => break,
                    _ = term.recv() => break,
                    _ = hangup.recv() => break,
                };
                let Some(super::LiveFrame {base, current, head}) = frame else {
                    if visible.is_some() { eprintln!("\nLive session ended."); break; }
                    bail!("No live overlay session for {db}. Start exec or mount with fix3 or newer as the same user, or omit --live after exit.");
                };
                if let Some(index) = &mut agents {
                    index.refresh(db).await?;
                }
                now = chrono::Local::now().format("%H:%M:%S").to_string();
                let (head, before) = match head {
                    Some((id, frame)) => (Some(id), Some(Arc::new(frame))),
                    None => (None, previous.take()),
                };
                let sample = Sample { base: File::open(base)?, before, after: Arc::new(current), time: now.clone(), head };
                if opts.since_last { previous = Some(sample.after.clone()); }
                let (report, table) = sample.report(&opts, state.alternate, screen, agents.as_ref())?;
                if !opts.since_last || report != "No changes\n" {
                    if opts.since_last { state.top = 0; state.saved = 0; }
                    page = Page::new(&report, table, screen.cols);
                    visible = Some(sample);
                }
                next = Instant::now() + Duration::from_secs(seconds);
            }
        }
        let Some(sample) = &visible else { continue };
        if rebuild {
            let (report, table) = sample.report(&opts, state.alternate, screen, agents.as_ref())?;
            page = Page::new(&report, table, screen.cols);
        }
        let mut title = screen.title(&now, seconds, opts.since_last);
        if let Some(commit) = sample.head {
            title = format!("Git HEAD {:.8}  {title}", commit.to_string());
        } else if !opts.since_last {
            title.push_str("  [base]");
        }
        if opts.since_last && sample.before.is_some() {
            title.push_str(&format!("  Last change {}", sample.time));
        }
        if keyboard.is_some() {
            page.draw(screen, &mut state, &title, style)?;
        } else {
            // No input terminal, e.g. stdin from /dev/null. Never silently
            // discard rows or advertise controls that cannot be used.
            print!("\x1b[2J\x1b[H{title}\n\n{}", page.header);
            for pair in page.offsets.windows(2) {
                let mut line = String::new();
                style.line(&mut line, &page.text[pair[0]..pair[1]]);
                println!("{line}");
            }
            if page.table() {
                println!("\n{}", page.summary);
            }
            io::stdout().flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn changed_lines_use_real_tags_and_correct_numbers() {
        let diff = TextDiff::from_lines("start\n-- old\nend\n", "start\n++ new\nextra\nend\n");
        let mut text = String::new();
        patch(&mut text, &diff, "a/file", "b/file").unwrap();
        assert!(text.contains("- DEL     2 │ -- old\n+ ADD     2 │ ++ new\n+ ADD     3 │ extra\n"));
        let mut styled = String::new();
        let style = Style {
            color: true,
            strike: true,
        };
        style.line(&mut styled, "--- a/file");
        assert!(!styled.contains(";9;91m"));
        style.line(&mut styled, "- DEL     2 │ -- old");
        assert!(styled.ends_with("\x1b[0;9;91m-- old\x1b[0m"));
    }

    #[test]
    fn wrapping_keeps_the_gutter_and_all_wide_characters() {
        let prefix = "- DEL     1 │ ";
        let body = "删除的文本，第二行。".repeat(100);
        let page = Page::new(&format!("{prefix}{body}"), false, 31);
        let mut seen = String::new();
        for pair in page.offsets.windows(2) {
            let line = &page.text[pair[0]..pair[1]];
            assert!(line.width() <= 31);
            seen.push_str(line.strip_prefix(prefix).unwrap());
        }
        assert_eq!(body, seen);
    }

    #[test]
    fn notice_missing_newline_and_escape_controls() {
        let diff = TextDiff::from_lines("one\u{7}\n", "two");
        let mut text = String::new();
        patch(&mut text, &diff, "a/file", "b/file").unwrap();
        assert!(!text.contains('\u{7}'));
        assert!(text.contains("\\ No newline at end of file"));
    }

    #[test]
    fn pages_cover_all_records_and_preserve_each_view_position() {
        let page = Page::new(&"a\n".repeat(400), false, 80);
        let mut state = State::default();
        for n in 1..20 {
            for &byte in b"\x1b[6~" {
                assert!(state.key(byte, 21, &page));
            }
            assert_eq!(state.top, n * 21);
        }
        state.key(b'f', 21, &page);
        assert_eq!(state.top, 399);
        state.key(b'p', 21, &page);
        assert_eq!(state.top, 0);
        state.key(b'p', 21, &page);
        assert_eq!(state.top, 399);
        state.key(b'g', 21, &page);
        state.key(b'k', 21, &page);
        assert_eq!(state.top, 0);
        assert!(!state.key(3, 21, &page));
    }
}
