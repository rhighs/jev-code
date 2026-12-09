use crate::app::SessionMeta;
use crate::layout::{clip_line, measure, one_line, short_dir};
use crate::theme::{Role, Theme};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) const BANNER_HEIGHT: usize = 4;

const MARGIN: u16 = 1;
const SHORTCUTS: [&str; 5] = [
    "/help",
    "! shell",
    "/show <path>",
    "/trace",
    "ctrl+o expand",
];

pub(crate) fn shimmer(text: &str, now_ms: f64, theme: Theme) -> Vec<Span<'static>> {
    const SPEED: f64 = 55.0;
    const LEAD: usize = 4;
    let ms = if now_ms.is_finite() {
        now_ms.max(0.0)
    } else {
        0.0
    };
    let graphemes: Vec<&str> = text.graphemes(true).collect();
    let cycle = graphemes.len() + 2 * LEAD;
    let head = ((ms / SPEED) % (cycle as f64)) as usize;
    let base_phase = ((ms / 3600.0) % 1.0) as f32;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style = None;
    for (index, grapheme) in graphemes.iter().enumerate() {
        let from_head = (index + LEAD).abs_diff(head);
        let style = match from_head {
            0 | 1 => match theme.accent_color(base_phase + index as f32 * 0.03, 0.85) {
                Some(color) => Style::default().fg(color).add_modifier(Modifier::BOLD),
                None => theme.style(Role::Primary).add_modifier(Modifier::BOLD),
            },
            2 | 3 => match theme.accent_color(base_phase + index as f32 * 0.03, 0.55) {
                Some(color) => Style::default().fg(color),
                None => theme.style(Role::Primary),
            },
            _ => theme.style(Role::Dim),
        };
        if run_style != Some(style) {
            if let Some(done) = run_style.take() {
                spans.push(Span::styled(std::mem::take(&mut run), done));
            }
            run_style = Some(style);
        }
        run.push_str(grapheme);
    }
    if let Some(style) = run_style {
        spans.push(Span::styled(run, style));
    }
    spans
}

fn title_line(meta: &SessionMeta, theme: Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "jev-code",
        theme
            .style(Role::AccentMagenta)
            .add_modifier(Modifier::BOLD),
    )];
    let version = theme.chrome_text(&one_line(&meta.version)).into_owned();
    if !version.is_empty() {
        spans.push(Span::styled(
            format!(" {version}"),
            theme.style(Role::Faint),
        ));
    }
    if let Some(replay) = meta
        .replay
        .as_deref()
        .map(|value| theme.chrome_text(&one_line(value)).into_owned())
        .filter(|value| !value.is_empty())
    {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(replay, theme.style(Role::Info)));
    }
    Line::from(spans)
}

fn meta_line(meta: &SessionMeta, room: u16, theme: Theme) -> Line<'static> {
    let room = usize::from(room);
    let mut spans = Vec::new();
    let mut used = 0usize;
    let model = theme.chrome_text(&one_line(&meta.model)).into_owned();
    if !model.is_empty() {
        let shown = model.split_once('/').map_or(model.as_str(), |(_, m)| m);
        used = measure(shown);
        spans.push(Span::styled(shown.to_owned(), theme.style(Role::Dim)));
    }
    let dir_raw = theme.chrome_text(&one_line(&meta.workspace)).into_owned();
    if !dir_raw.is_empty() {
        let sep_w = if spans.is_empty() { 0 } else { 2 };
        if let Some(avail) = room.checked_sub(used + sep_w) {
            let full = short_dir(&dir_raw, usize::MAX, theme.overflow());
            let cap = (room / 2).max(14).min(avail);
            let dir = if measure(&full) <= avail {
                Some(full)
            } else if avail >= 10 {
                Some(short_dir(&dir_raw, cap, theme.overflow()))
            } else {
                None
            };
            if let Some(dir) = dir
                && measure(&dir) <= avail
            {
                if sep_w > 0 {
                    spans.push(Span::raw("  "));
                }
                used += sep_w + measure(&dir);
                spans.push(Span::styled(dir, theme.style(Role::Faint)));
            }
        }
    }
    if let Some(branch) = meta.branch.as_deref() {
        let branch = theme.chrome_text(&one_line(branch)).into_owned();
        let sep_w = if spans.is_empty() { 0 } else { 2 };
        if !branch.is_empty() && used + sep_w + measure(&branch) <= room {
            if sep_w > 0 {
                spans.push(Span::raw("  "));
            }
            used += sep_w + measure(&branch);
            spans.push(Span::styled(branch, theme.style(Role::Info)));
        }
    }
    let perms = theme.chrome_text(&one_line(&meta.permissions)).into_owned();
    if !perms.is_empty() {
        let sep_w = if spans.is_empty() { 0 } else { 2 };
        if used + sep_w + measure(&perms) <= room {
            if sep_w > 0 {
                spans.push(Span::raw("  "));
            }
            let role = if perms.eq_ignore_ascii_case("auto") {
                Role::ModeOn
            } else {
                Role::Faint
            };
            spans.push(Span::styled(perms, theme.style(role)));
        }
    }
    Line::from(spans)
}

fn fit_shortcuts(items: &[&str], room: u16, theme: Theme) -> Line<'static> {
    let mut shortcuts: Vec<&str> = items.to_vec();
    while shortcuts.len() > 1 && measure(&shortcuts.join("   ")) > usize::from(room) {
        shortcuts.pop();
    }
    Line::from(Span::styled(
        shortcuts.join("   "),
        theme.style(Role::Faint),
    ))
}

pub(crate) fn welcome_lines(
    meta: &SessionMeta,
    width: u16,
    max_height: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    if width < 10 || max_height == 0 {
        return Vec::new();
    }
    let inner = width.saturating_sub(2 * MARGIN).max(1);
    let indent = |line: Line<'static>| {
        let mut spans = vec![Span::raw(" ".repeat(usize::from(MARGIN)))];
        spans.extend(line.spans);
        clip_line(Line::from(spans), width, theme)
    };

    let title = indent(title_line(meta, theme));
    let meta_row = meta_line(meta, inner, theme);
    let shortcuts = indent(fit_shortcuts(&SHORTCUTS, inner, theme));

    let max_rows = usize::from(max_height);
    let mut rows = vec![title];
    if !meta_row.spans.is_empty() {
        rows.push(indent(meta_row));
    }
    if rows.len() + 2 <= max_rows {
        rows.push(Line::default());
        rows.push(shortcuts);
    } else if rows.len() < max_rows {
        rows.push(shortcuts);
    }
    rows.truncate(max_rows);
    rows
}
