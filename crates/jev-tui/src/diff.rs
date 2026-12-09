use crate::layout::{clip_line, expand_tabs, sanitise};
use crate::theme::{Role, Theme};
use jev_core::diff::{DiffKind, DiffLine};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

pub const COMPACT_LIMIT: usize = 8;
pub const EXPANDED_LIMIT: usize = 200;

enum Row<'a> {
    Add(&'a str),
    Remove(&'a str),
    Context(&'a str),
    Separator(Option<&'a str>),
}

pub fn diff_stats(hunk: &[DiffLine]) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in hunk {
        match line.kind {
            DiffKind::Add => added += 1,
            DiffKind::Remove => removed += 1,
            DiffKind::Context | DiffKind::Skip => {}
        }
    }
    (added, removed)
}

pub fn render(
    hunk: &[DiffLine],
    compact: bool,
    limit: usize,
    width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    let mut rows: Vec<Row<'_>> = Vec::new();
    let mut skipped_gap = false;
    for line in hunk {
        match line.kind {
            DiffKind::Context | DiffKind::Skip if compact => {
                if !rows.is_empty() {
                    skipped_gap = true;
                }
            }
            DiffKind::Add => {
                if skipped_gap {
                    rows.push(Row::Separator(None));
                    skipped_gap = false;
                }
                rows.push(Row::Add(&line.text));
            }
            DiffKind::Remove => {
                if skipped_gap {
                    rows.push(Row::Separator(None));
                    skipped_gap = false;
                }
                rows.push(Row::Remove(&line.text));
            }
            DiffKind::Context => rows.push(Row::Context(&line.text)),
            DiffKind::Skip => rows.push(Row::Separator(Some(&line.text))),
        }
    }
    if compact {
        while matches!(rows.last(), Some(Row::Separator(_))) {
            rows.pop();
        }
    }
    let total = rows.len();
    let visible = &rows[..total.min(limit)];
    let spans = emphasis(visible);
    let mut out: Vec<Line<'static>> = visible
        .iter()
        .zip(spans)
        .map(|(row, span)| row_line(row, span, compact, width, theme))
        .collect();
    if total > limit {
        out.push(omitted(total - limit, width, theme));
    }
    out
}

pub fn omitted(count: usize, width: u16, theme: Theme) -> Line<'static> {
    let text = format!("  +{count} more line{}", if count == 1 { "" } else { "s" });
    clip_line(
        Line::from(Span::styled(text, theme.style(Role::Faint))),
        width,
        theme,
    )
}

fn row_line(
    row: &Row<'_>,
    emphasis: Option<(usize, usize)>,
    compact: bool,
    width: u16,
    theme: Theme,
) -> Line<'static> {
    let (sign, text, role, strong) = match row {
        Row::Add(text) => ("+", *text, Role::DiffAdded, Role::DiffAddedEmphasis),
        Row::Remove(text) => ("-", *text, Role::DiffRemoved, Role::DiffRemovedEmphasis),
        Row::Context(text) => (" ", *text, Role::Dim, Role::Dim),
        Row::Separator(note) => {
            let label = match note {
                Some(text) if !compact => {
                    format!(
                        "  {} {}",
                        theme.rule(3),
                        theme.chrome_text(&sanitise(text).replace('\t', " "))
                    )
                }
                _ => format!("  {}", theme.rule(3)),
            };
            return clip_line(
                Line::from(Span::styled(label, theme.style(Role::DiffHunk))),
                width,
                theme,
            );
        }
    };
    let clean = expand_tabs(&sanitise(text));
    let graphemes: Vec<&str> = clean.graphemes(true).collect();
    let mut spans = vec![Span::styled(format!("  {sign} "), theme.style(role))];
    match emphasis.filter(|(start, end)| start < end && *end <= graphemes.len()) {
        Some((start, end)) => {
            let piece = |range: std::ops::Range<usize>| graphemes[range].concat();
            if start > 0 {
                spans.push(Span::styled(piece(0..start), theme.style(role)));
            }
            spans.push(Span::styled(piece(start..end), theme.style(strong)));
            if end < graphemes.len() {
                spans.push(Span::styled(piece(end..graphemes.len()), theme.style(role)));
            }
        }
        None => spans.push(Span::styled(clean, theme.style(role))),
    }
    clip_line(Line::from(spans), width, theme)
}

fn emphasis(rows: &[Row<'_>]) -> Vec<Option<(usize, usize)>> {
    let mut spans = vec![None; rows.len()];
    let mut index = 0;
    while index < rows.len() {
        let removed_start = index;
        while matches!(rows.get(index), Some(Row::Remove(_))) {
            index += 1;
        }
        let removed_count = index - removed_start;
        let added_start = index;
        while matches!(rows.get(index), Some(Row::Add(_))) {
            index += 1;
        }
        if removed_count == 0 || added_start == index {
            index = index.max(removed_start + 1);
            continue;
        }
        for offset in 0..removed_count.min(index - added_start) {
            let (Some(Row::Remove(old)), Some(Row::Add(new))) = (
                rows.get(removed_start + offset),
                rows.get(added_start + offset),
            ) else {
                continue;
            };
            let old_clean = expand_tabs(&sanitise(old));
            let new_clean = expand_tabs(&sanitise(new));
            let old: Vec<&str> = old_clean.graphemes(true).collect();
            let new: Vec<&str> = new_clean.graphemes(true).collect();
            let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
            let suffix = old[prefix..]
                .iter()
                .rev()
                .zip(new[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            if prefix + suffix == 0 {
                continue;
            }
            spans[removed_start + offset] = Some((prefix, old.len() - suffix));
            spans[added_start + offset] = Some((prefix, new.len() - suffix));
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::{COMPACT_LIMIT, EXPANDED_LIMIT, diff_stats, render};
    use crate::theme::{ColorTier, GlyphTier, Role, Theme};
    use jev_core::diff::diff_lines;
    use ratatui::style::Modifier;

    #[test]
    fn compact_diff_emphasizes_changed_graphemes_and_separates_hunks() {
        let before = "a\nlet x = 1;\n1\n2\n3\n4\n5\ny\n";
        let after = "a\nlet x = 42;\n1\n2\n3\n4\n5\nY\n";
        let hunk = diff_lines(before, after, 2);
        assert_eq!(diff_stats(&hunk), (2, 2));

        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let compact = render(&hunk, true, COMPACT_LIMIT, 80, theme);
        let text: Vec<String> = compact.iter().map(ToString::to_string).collect();
        assert_eq!(
            text,
            [
                "  - let x = 1;",
                "  + let x = 42;",
                "  ───",
                "  - y",
                "  + Y",
            ]
        );
        let removed_em: Vec<String> = compact[0]
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.to_string())
            .collect();
        let added_em: Vec<String> = compact[1]
            .spans
            .iter()
            .filter(|s| s.style == theme.style(Role::DiffAddedEmphasis))
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(removed_em, ["1"]);
        assert_eq!(added_em, ["42"]);

        let expanded = render(&hunk, false, EXPANDED_LIMIT, 80, theme);
        assert!(expanded.len() > compact.len());
        assert!(expanded.iter().any(|l| l.to_string() == "    a"));
    }

    #[test]
    fn long_diff_reports_omitted_lines() {
        let before = "";
        let after: String = (0..12).map(|i| format!("line {i}\n")).collect();
        let hunk = diff_lines(before, &after, 2);
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let lines = render(&hunk, true, COMPACT_LIMIT, 80, theme);
        assert_eq!(lines.len(), COMPACT_LIMIT + 1);
        assert_eq!(lines[COMPACT_LIMIT].to_string(), "  +4 more lines");
    }
}
