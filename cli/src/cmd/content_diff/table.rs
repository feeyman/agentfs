//! Compact statistics for the live viewer. Compute widths in terminal cells.
use std::fmt::Write;
use terminal_size::{terminal_size_of, Height, Width};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy)]
pub(super) struct Screen {
    pub cols: usize,
    pub rows: usize,
}

impl Screen {
    pub fn current() -> Self {
        match terminal_size_of(std::io::stdout()) {
            Some((Width(w), Height(h))) => Self {
                cols: w.into(),
                rows: h.into(),
            },
            // Never discard paths or rows in a redirected report.
            None => Self {
                cols: usize::MAX,
                rows: usize::MAX,
            },
        }
    }

    pub fn title(self, time: &str, seconds: u64, since_last: bool) -> String {
        let mode = if since_last { " (since last)" } else { "" };
        let title = format!("Live diff{mode}  {time}  every {seconds}s  Ctrl+C to stop");
        if title.len() <= self.cols {
            title
        } else {
            shorten(&format!("Live diff  {time}  {seconds}s  Ctrl+C"), self.cols)
        }
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut n = bytes as f64;
    for unit in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        n /= 1024.0;
        if n < 1024.0 {
            return format!("{n:.1} {unit}");
        }
    }
    unreachable!("u64 fits in exabytes")
}

// Preserve the filename and the start of the path when space is tight.
pub(super) fn shorten(name: &str, width: usize) -> String {
    if name.width() <= width {
        return name.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut available = width - 1;
    let mut start = 0;
    for (i, c) in name.char_indices() {
        let n = c.width().unwrap_or(0);
        if n > available || available - n < 2 * (width - 1) / 3 {
            break;
        }
        available -= n;
        start = i + c.len_utf8();
    }
    let mut end = name.len();
    for (i, c) in name.char_indices().rev() {
        let n = c.width().unwrap_or(0);
        if n > available || i < start {
            break;
        }
        available -= n;
        end = i;
    }
    format!("{}…{}", &name[..start], &name[end..])
}

pub(super) struct Row {
    pub(super) agent: Option<String>,
    status: char,
    path: String,
    size: String,
    added: String,
    deleted: String,
}

impl Row {
    pub fn new(status: char, path: String, bytes: u64, lines: Option<(usize, usize)>) -> Self {
        let (added, deleted) = match lines {
            Some((a, d)) => (format!("+{a}"), format!("-{d}")),
            None => ("-".into(), "-".into()),
        };
        Self {
            agent: None,
            status,
            path,
            size: size(bytes),
            added,
            deleted,
        }
    }
}

pub(super) fn format_table(
    screen: Screen,
    rows: &mut [Row],
    added: usize,
    deleted: usize,
) -> String {
    let count = rows.len();
    // Within each optional agent group, put root files before nested directories.
    rows.sort_by_cached_key(|row| {
        let (dir, name) = row.path.rsplit_once('/').unwrap_or(("", &row.path));
        (row.agent.clone(), dir.to_lowercase(), name.to_lowercase())
    });
    let mut summary = format!(
        "{count} {} changed, {added} {}(+), {deleted} {}(-)",
        if count == 1 { "file" } else { "files" },
        if added == 1 {
            "insertion"
        } else {
            "insertions"
        },
        if deleted == 1 {
            "deletion"
        } else {
            "deletions"
        }
    );
    if summary.len() > screen.cols {
        summary = format!("{count} files  +{added}  -{deleted}");
    }

    let wide = screen.cols >= 62;
    let tiny = screen.cols < 42;
    let headers = if tiny {
        ["S", "FILE", "SIZE", "+", "-"]
    } else {
        ["STATUS", "FILE", "SIZE", "ADDED", "DELETED"]
    };
    let gap = if wide { 2 } else { 1 };
    let status = headers[0].len() + gap;
    let size = rows
        .iter()
        .map(|r| r.size.len())
        .max()
        .unwrap_or(0)
        .max(if wide { 9 } else { 4 });
    let plus = rows
        .iter()
        .map(|r| r.added.len())
        .max()
        .unwrap_or(0)
        .max(headers[3].len())
        + gap;
    let minus = rows
        .iter()
        .map(|r| r.deleted.len())
        .max()
        .unwrap_or(0)
        .max(headers[4].len())
        + if wide { 4 } else { 1 };
    let fixed = status + size + plus + minus + gap;
    let agent_width = rows
        .iter()
        .filter_map(|r| r.agent.as_deref())
        .map(UnicodeWidthStr::width)
        .max()
        .map(|n| {
            n.max(5).min(
                (screen.cols / 3)
                    .min(screen.cols.saturating_sub(fixed + gap + 8))
                    .max(5),
            )
        });
    let fixed = fixed + agent_width.map_or(0, |n| n + gap);
    let file = rows
        .iter()
        .map(|r| r.path.width())
        .max()
        .unwrap_or(0)
        .max(25)
        .min(screen.cols.saturating_sub(fixed));
    let width = fixed + file;
    if file < 4 {
        // Even the smallest viewport must keep every file accessible.
        let mut out = if agent_width.is_some() {
            String::from("S AGENT FILE\n------------\n")
        } else {
            String::from("S FILE\n------\n")
        };
        for row in rows {
            let prefix = row.agent.as_ref().map_or_else(String::new, |name| {
                format!("{} ", shorten(name, screen.cols / 3))
            });
            writeln!(
                out,
                "{} {prefix}{}",
                row.status,
                shorten(&row.path, screen.cols.saturating_sub(2 + prefix.width()))
            )
            .unwrap();
        }
        writeln!(out, "\n{}", shorten(&summary, screen.cols)).unwrap();
        return out;
    }
    let mut out = String::new();
    let emit = |out: &mut String, agent: &str, [s, path, bytes, a, d]: [&str; 5]| {
        write!(out, "{s:<status$}").unwrap();
        if let Some(width) = agent_width {
            let name = shorten(agent, width);
            let pad = width - name.width() + gap;
            write!(out, "{name}{:pad$}", "").unwrap();
        }
        let path = shorten(path, file);
        let pad = file - path.width() + gap;
        writeln!(out, "{path}{:pad$}{bytes:<size$}{a:>plus$}{d:>minus$}", "").unwrap();
    };
    emit(&mut out, "AGENT", headers);
    writeln!(out, "{}", "-".repeat(width)).unwrap();
    // The interactive pager slices this report, keeping the header and totals.
    for r in rows {
        emit(
            &mut out,
            r.agent.as_deref().unwrap_or(""),
            [
                &r.status.to_string(),
                &r.path,
                &r.size,
                &r.added,
                &r.deleted,
            ],
        );
    }
    writeln!(out, "\n{summary}").unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_layout() {
        let screen = Screen { cols: 80, rows: 24 };
        let mut rows = [
            Row::new('M', "README.md".into(), 2150, Some((32, 12))),
            Row::new('A', ".gitignore".into(), 128, Some((8, 0))),
            Row::new('A', "ceph-vs-juicefs.md".into(), 4300, Some((125, 0))),
            Row::new('A', "ceph_health_check.sh".into(), 8806, Some((236, 0))),
            Row::new('A', "output/result.txt".into(), 512, Some((10, 0))),
        ];
        assert_eq!(
            screen.title("10:35:44", 2, false),
            "Live diff  10:35:44  every 2s  Ctrl+C to stop"
        );
        assert_eq!(
            format_table(screen, &mut rows, 411, 12),
            "STATUS  FILE                       SIZE       ADDED    DELETED
--------------------------------------------------------------
A       .gitignore                 128 B         +8         -0
A       ceph-vs-juicefs.md         4.2 KB      +125         -0
A       ceph_health_check.sh       8.6 KB      +236         -0
M       README.md                  2.1 KB       +32        -12
A       output/result.txt          512 B        +10         -0

5 files changed, 411 insertions(+), 12 deletions(-)
"
        );
    }

    #[test]
    fn narrow_and_short_terminals() {
        let mut rows: Vec<_> = (0..32)
            .map(|i| {
                Row::new(
                    'A',
                    format!("项目/UCS/非常长的目录名/检查结果{i}.txt"),
                    2024,
                    Some((12345, 0)),
                )
            })
            .collect();
        for cols in [32, 42, 50, 62, 72, 88] {
            let text = format_table(Screen { cols, rows: 12 }, &mut rows, 395040, 0);
            assert!(text.lines().all(|line| line.width() <= cols), "{text}");
            assert_eq!(text.lines().count(), 36);
            assert!(text.contains("32 files"));
        }
    }

    #[test]
    fn shared_paths_align_by_agent_in_terminal_cells() {
        let mut rows = [
            Row::new('M', "测试.txt".into(), 2048, Some((3, 2))),
            Row::new('A', "new".into(), 512, Some((1, 0))),
        ];
        rows[0].agent = Some("助手+qwen".into());
        rows[1].agent = Some("codex".into());
        for cols in [16, 32, 42, 65, 80, usize::MAX] {
            let text = format_table(Screen { cols, rows: 24 }, &mut rows, 4, 2);
            assert!(text.lines().all(|line| line.width() <= cols), "{text}");
            assert!(text.lines().next().unwrap().contains("AGENT"));
            if cols >= 65 {
                let mut lines = text.lines();
                let header = lines.next().unwrap();
                let first = lines.nth(1).unwrap();
                let second = lines.next().unwrap();
                assert!(first.contains("codex"));
                assert!(second.contains("助手+qwen"));
                assert_eq!(header.find("FILE"), first.find("new"));
                assert_eq!(
                    header.find("FILE").unwrap(),
                    second.split("测试").next().unwrap().width()
                );
                assert_eq!(header.width(), second.width());
            }
        }
    }

    #[test]
    fn redirected_reports_have_full_paths_and_no_row_cap() {
        let name = "区".repeat(100);
        let mut rows = [Row::new('D', name.clone(), 0, None)];
        let text = format_table(
            Screen {
                cols: usize::MAX,
                rows: usize::MAX,
            },
            &mut rows,
            0,
            0,
        );
        assert!(text.contains(&name));
        assert!(text.contains("0 B"));
        assert_eq!(
            text.lines().next().unwrap().width(),
            text.lines().nth(2).unwrap().width()
        );
    }
}
