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

#[cfg(test)]
mod tests {
    use super::*;

    fn show(hunk: &[DiffLine]) -> Vec<String> {
        hunk.iter()
            .map(|line| format!("{}{}", marker(line.kind), line.text))
            .collect()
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
