#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Context,
    Remove,
    Add,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
}

fn split(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect()
}

pub fn diff_lines(before: &str, after: &str, context: usize) -> Vec<DiffLine> {
    let (a, b) = (split(before), split(after));
    let (n, m) = (a.len(), b.len());
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut raw = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            raw.push(line(DiffKind::Context, a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j >= m || table[i + 1][j] >= table[i][j + 1]) {
            raw.push(line(DiffKind::Remove, a[i]));
            i += 1;
        } else {
            raw.push(line(DiffKind::Add, b[j]));
            j += 1;
        }
    }
    let changed: Vec<usize> = raw
        .iter()
        .enumerate()
        .filter(|(_, line)| line.kind != DiffKind::Context)
        .map(|(index, _)| index)
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut skipped = 0;
    for (index, line) in raw.into_iter().enumerate() {
        if changed.iter().any(|at| at.abs_diff(index) <= context) {
            if skipped > 0 && !out.is_empty() {
                out.push(DiffLine {
                    kind: DiffKind::Skip,
                    text: format!("{skipped} unchanged lines"),
                });
            }
            skipped = 0;
            out.push(line);
        } else {
            skipped += 1;
        }
    }
    out
}

fn line(kind: DiffKind, text: &str) -> DiffLine {
    DiffLine {
        kind,
        text: text.to_owned(),
    }
}

pub fn marker(kind: DiffKind) -> &'static str {
    match kind {
        DiffKind::Context => " ",
        DiffKind::Remove => "-",
        DiffKind::Add => "+",
        DiffKind::Skip => "…",
    }
}

pub fn format_hunk(hunk: &[DiffLine]) -> Vec<String> {
    hunk.iter()
        .map(|line| format!("{}{}", marker(line.kind), line.text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(hunk: &[DiffLine]) -> Vec<String> {
        format_hunk(hunk)
    }

    #[test]
    fn changed_lines_have_two_context_lines_on_either_side() {
        let before = "a\nb\nc\nd\nprint('Correct', None)\ne\nf\ng\nh\n";
        let after = "a\nb\nc\nd\nprint('Correct')\ne\nf\ng\nh\n";
        assert_eq!(
            format_hunk(&diff_lines(before, after, 2)),
            [
                " c",
                " d",
                "-print('Correct', None)",
                "+print('Correct')",
                " e",
                " f"
            ]
        );
    }

    #[test]
    fn identical_inputs_and_trailing_newlines_make_no_phantom_lines() {
        for (before, after) in [("x\ny\n", "x\ny\n"), ("", ""), ("a\nb", "a\nb\n")] {
            assert!(diff_lines(before, after, 2).is_empty());
        }
        assert_eq!(format_hunk(&diff_lines("a\n", "b", 2)), ["-a", "+b"]);
        assert_eq!(
            format_hunk(&diff_lines("a\nb", "c\nd", 2)),
            ["-a", "-b", "+c", "+d"]
        );
    }

    #[test]
    fn distant_changes_mark_the_skipped_span() {
        assert_eq!(
            format_hunk(&diff_lines(
                "x\n1\n2\n3\n4\n5\n6\n7\ny",
                "X\n1\n2\n3\n4\n5\n6\n7\nY",
                2
            )),
            [
                "-x",
                "+X",
                " 1",
                " 2",
                "…3 unchanged lines",
                " 6",
                " 7",
                "-y",
                "+Y"
            ]
        );
    }

    #[test]
    fn keeps_context_around_changes_and_skips_the_rest() {
        let before = "a\nb\nc\nd\ne\nf\ng\n";
        let after = "a\nb\nc\nD\ne\nf\ng\n";
        assert_eq!(
            show(&diff_lines(before, after, 1)),
            [" c", "-d", "+D", " e"]
        );
        assert_eq!(
            show(&diff_lines("a\nx\nb\nc\nd\ny\n", "a\nX\nb\nc\nd\nY\n", 0)),
            ["-x", "+X", "…3 unchanged lines", "-y", "+Y"]
        );
        assert!(diff_lines("same", "same", 2).is_empty());
        assert_eq!(show(&diff_lines("", "x", 2)), ["+x"]);
    }
}
