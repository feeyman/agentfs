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
    // Show root files first, then group nested files by directory.
    rows.sort_by_cached_key(|row| {
        let (dir, name) = row.path.rsplit_once('/').unwrap_or(("", &row.path));
        (dir.to_lowercase(), name.to_lowercase())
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
        let mut out = String::from("S FILE\n------\n");
        for row in rows {
            writeln!(
                out,
                "{} {}",
                row.status,
                shorten(&row.path, screen.cols.saturating_sub(2))
            )
            .unwrap();
        }
        writeln!(out, "\n{}", shorten(&summary, screen.cols)).unwrap();
        return out;
    }
    let mut out = String::new();
    let emit = |out: &mut String, [s, path, bytes, a, d]: [&str; 5]| {
        let path = shorten(path, file);
        let pad = file - path.width() + gap;
        writeln!(
            out,
            "{s:<status$}{path}{:pad$}{bytes:<size$}{a:>plus$}{d:>minus$}",
            ""
        )
        .unwrap();
    };
    emit(&mut out, headers);
    writeln!(out, "{}", "-".repeat(width)).unwrap();
    // The interactive pager slices this report, keeping the header and totals.
    for r in rows {
        emit(
            &mut out,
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
