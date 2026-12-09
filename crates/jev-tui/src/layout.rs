use crate::theme::{Role, Theme};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::sync::OnceLock;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub use jev_core::terminal_style::sanitise;

pub const MIN_VIEWPORT: u16 = 6;
pub const MAX_VIEWPORT: u16 = 22;
pub const NARROW_WIDTH: u16 = 60;
pub const COMPOSER_INSET: u16 = 4;
pub const TAIL_GAP: u16 = 1;

pub fn inline_height(total: u16) -> u16 {
    let preferred = (total / 3).clamp(MIN_VIEWPORT, MAX_VIEWPORT);
    preferred.min(total.saturating_sub(1).max(2)).min(total)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub tail: Rect,
    pub live: Rect,
    pub rule: Rect,
    pub prompt: Rect,
    pub bottom: Rect,
    pub status: Rect,
}

pub fn viewport_layout(area: Rect, prompt_lines: u16, live: bool) -> Viewport {
    let status_height = area.height.min(1);
    let bottom_height = u16::from(area.height >= 3);
    let rule_height = area.height.saturating_sub(3).min(1);
    let live_height = u16::from(live && area.height >= MIN_VIEWPORT);
    let tail_min = u16::from(area.height >= 5);
    let live_gap = u16::from(live && area.height >= 7);
    let chrome = status_height + bottom_height + rule_height + live_height + tail_min + live_gap;
    let prompt_min = u16::from(area.height >= 2);
    let prompt_height = prompt_lines
        .max(prompt_min)
        .min(area.height.saturating_sub(chrome));
    let remaining = area.height.saturating_sub(chrome + prompt_height);
    let live_gap = live_gap.max(live_height.min(remaining));
    let status_y = area.bottom().saturating_sub(status_height);
    let bottom_y = status_y.saturating_sub(bottom_height);
    let prompt_y = bottom_y.saturating_sub(prompt_height);
    let rule_y = prompt_y.saturating_sub(rule_height);
    let live_y = rule_y.saturating_sub(live_height);
    let tail_height = live_y.saturating_sub(live_gap).saturating_sub(area.y);
    let gap = TAIL_GAP
        .saturating_sub(live_gap)
        .min(tail_height.saturating_sub(1));
    Viewport {
        tail: Rect::new(area.x, area.y, area.width, tail_height.saturating_sub(gap)),
        live: Rect::new(area.x, live_y, area.width, live_height),
        rule: Rect::new(area.x, rule_y, area.width, rule_height),
        prompt: Rect::new(area.x, prompt_y, area.width, prompt_height),
        bottom: Rect::new(area.x, bottom_y, area.width, bottom_height),
        status: Rect::new(area.x, status_y, area.width, status_height),
    }
}

pub fn is_clean(input: &str) -> bool {
    !input
        .chars()
        .any(|ch| ch == '\u{1b}' || ch == '\u{9b}' || (ch.is_control() && ch != '\n' && ch != '\t'))
}

pub fn one_line(input: &str) -> String {
    sanitise(input)
        .replace('\t', " ")
        .split('\n')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn expand_tabs(input: &str) -> String {
    if !input.contains('\t') {
        return input.to_owned();
    }
    expand_tabs_from(input, &mut 0)
}

pub fn expand_tabs_from(input: &str, column: &mut usize) -> String {
    let mut out = String::with_capacity(input.len());
    for grapheme in input.graphemes(true) {
        if grapheme == "\t" {
            let stop = 4 - *column % 4;
            out.extend(std::iter::repeat_n(' ', stop));
            *column += stop;
            continue;
        }
        if grapheme == "\n" {
            out.push('\n');
            *column = 0;
            continue;
        }
        out.push_str(grapheme);
        *column += grapheme_width(grapheme);
    }
    out
}

pub fn clean(input: &str) -> String {
    expand_tabs(&sanitise(input))
}

pub fn grapheme_width(grapheme: &str) -> usize {
    if grapheme.len() == 1 {
        let b = grapheme.as_bytes()[0];
        return usize::from((0x20..0x7f).contains(&b));
    }
    if grapheme.chars().all(char::is_control) {
        return 0;
    }
    UnicodeWidthStr::width(grapheme)
}

pub fn measure(input: &str) -> usize {
    if input.is_ascii() && !input.contains('\u{1b}') {
        return input
            .bytes()
            .filter(|byte| (0x20..0x7f).contains(byte))
            .count();
    }
    if is_clean(input) {
        return input.graphemes(true).map(grapheme_width).sum();
    }
    sanitise(input).graphemes(true).map(grapheme_width).sum()
}

pub fn measured(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| measure(span.content.as_ref()))
        .sum()
}

pub fn blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| {
        let text = span.content.as_ref();
        if text.is_ascii() && !text.contains('\u{1b}') {
            return !text.bytes().any(|b| (0x20..0x7f).contains(&b));
        }
        if !is_clean(text) {
            return measure(text) == 0;
        }
        text.graphemes(true)
            .all(|grapheme| grapheme_width(grapheme) == 0)
    })
}

pub fn wrap_spans(spans: &[Span<'static>], width: u16) -> Vec<Line<'static>> {
    wrap_spans_cursor(spans, width, None).0
}

pub(crate) fn wrap_spans_cursor(
    spans: &[Span<'static>],
    width: u16,
    cursor_span: Option<usize>,
) -> (Vec<Line<'static>>, Option<usize>) {
    let limit = usize::from(width.max(1));
    let total_bytes: usize = spans.iter().map(|span| span.content.len()).sum();
    if total_bytes <= limit
        && spans
            .iter()
            .all(|span| span.content.bytes().all(|b| (0x20..0x7f).contains(&b)))
    {
        let mut merged: Vec<Span<'static>> = Vec::with_capacity(spans.len());
        let mut has_cursor = false;
        for (idx, span) in spans.iter().enumerate() {
            if span.content.is_empty() {
                continue;
            }
            if cursor_span == Some(idx) {
                has_cursor = true;
            }
            if let Some(last) = merged.last_mut()
                && last.style == span.style
            {
                last.content.to_mut().push_str(&span.content);
                continue;
            }
            merged.push(span.clone());
        }
        if let Some(last) = merged.last_mut()
            && !last.style.add_modifier.contains(Modifier::REVERSED)
        {
            let trimmed = last.content.trim_end_matches(' ').len();
            if trimmed != last.content.len() {
                last.content.to_mut().truncate(trimmed);
            }
            if last.content.is_empty() {
                merged.pop();
            }
        }
        return (vec![Line::from(merged)], has_cursor.then_some(0));
    }
    let mut clusters: Vec<Cluster<'_>> = Vec::with_capacity(total_bytes);
    for (idx, span) in spans.iter().enumerate() {
        let is_cursor = cursor_span == Some(idx);
        for grapheme in span.content.graphemes(true) {
            clusters.push(Cluster {
                text: grapheme,
                style: span.style,
                width: grapheme_width(grapheme),
                whitespace: grapheme.chars().all(char::is_whitespace),
                cursor: is_cursor,
            });
        }
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Cluster<'_>> = Vec::new();
    let mut current_width = 0usize;
    let mut cursor_row: Option<usize> = None;

    for cluster in clusters {
        if cluster.text == "\n" {
            push_line(&mut lines, std::mem::take(&mut current), &mut cursor_row);
            current_width = 0;
            continue;
        }
        if cluster.text == "\r" {
            continue;
        }
        loop {
            if current.is_empty() {
                current_width = cluster.width;
                current.push(cluster);
                break;
            }
            if current_width.saturating_add(cluster.width) <= limit {
                current_width = current_width.saturating_add(cluster.width);
                current.push(cluster);
                break;
            }
            let Some(index) = current.iter().rposition(|item| item.whitespace) else {
                push_line(&mut lines, std::mem::take(&mut current), &mut cursor_row);
                current_width = 0;
                continue;
            };
            let mut remainder = current.split_off(index.saturating_add(1));
            trim_trailing(&mut current);
            if current.is_empty() {
                current.clear();
            } else {
                push_line(&mut lines, std::mem::take(&mut current), &mut cursor_row);
            }
            trim_leading(&mut remainder);
            current = remainder;
            current_width = current.iter().map(|item| item.width).sum();
        }
    }
    if !current.is_empty() || lines.is_empty() {
        push_line(&mut lines, current, &mut cursor_row);
    }
    (lines, cursor_row)
}

pub fn wrap_text(input: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    let text = expand_tabs(&sanitise(input));
    let mut lines = Vec::new();
    for logical in text.split('\n') {
        if logical.is_empty() {
            lines.push(Line::default());
            continue;
        }
        lines.extend(wrap_spans(
            &[Span::styled(logical.to_owned(), style)],
            width,
        ));
    }
    if lines.is_empty() {
        lines.push(Line::default());
    }
    lines
}

pub fn clip_line(line: Line<'static>, width: u16, theme: Theme) -> Line<'static> {
    let limit = usize::from(width.max(1));
    if measured(&line) <= limit {
        return line;
    }
    let marker = theme.overflow();
    let keep = limit.saturating_sub(grapheme_width(marker));
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in line.spans {
        let mut text = String::new();
        for grapheme in span.content.graphemes(true) {
            let w = grapheme_width(grapheme);
            if used.saturating_add(w) > keep {
                if !text.is_empty() {
                    spans.push(Span::styled(text, span.style));
                }
                spans.push(Span::styled(marker.to_owned(), theme.style(Role::Faint)));
                return Line::from(spans);
            }
            text.push_str(grapheme);
            used = used.saturating_add(w);
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
    }
    spans.push(Span::styled(marker.to_owned(), theme.style(Role::Faint)));
    Line::from(spans)
}

pub fn fit_end(text: &str, room: usize, overflow: &str) -> String {
    if measure(text) <= room {
        return text.to_owned();
    }
    let mark_w = grapheme_width(overflow);
    if room < mark_w {
        let mut out = String::new();
        let mut used = 0;
        for grapheme in text.graphemes(true) {
            let w = grapheme_width(grapheme);
            if used + w > room {
                break;
            }
            out.push_str(grapheme);
            used += w;
        }
        return out;
    }
    let keep = room - mark_w;
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let w = grapheme_width(grapheme);
        if used + w > keep {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push_str(overflow);
    out
}

fn cached_home() -> Option<&'static str> {
    static HOME: OnceLock<Option<String>> = OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()
            .filter(|h| !h.is_empty() && h != "/" && h != "\\")
    })
    .as_deref()
}

pub fn short_dir(dir: &str, max: usize, ellipsis: &str) -> String {
    short_dir_with_home(dir, cached_home(), max, ellipsis)
}

pub fn short_dir_with_home(dir: &str, home: Option<&str>, max: usize, ellipsis: &str) -> String {
    let dir = match home.and_then(|h| dir.strip_prefix(h)) {
        Some("") => "~".to_owned(),
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => dir.to_owned(),
    };
    if measure(&dir) <= max {
        return dir;
    }
    if max == 0 {
        return String::new();
    }
    let ell_w = measure(ellipsis);
    if max <= ell_w {
        return if ell_w <= max {
            ellipsis.to_owned()
        } else {
            String::new()
        };
    }
    let budget = max - ell_w;
    let head_budget = budget.div_ceil(2);
    let tail_budget = budget - head_budget;
    let graphemes: Vec<&str> = dir.graphemes(true).collect();
    let mut head = String::new();
    let mut head_w = 0usize;
    let mut head_count = 0usize;
    for &g in &graphemes {
        let gw = grapheme_width(g);
        if head_w + gw > head_budget {
            break;
        }
        head.push_str(g);
        head_w += gw;
        head_count += 1;
    }
    let mut tail_w = 0usize;
    let mut tail_start = graphemes.len();
    for (idx, &g) in graphemes.iter().enumerate().skip(head_count).rev() {
        let gw = grapheme_width(g);
        if tail_w + gw > tail_budget {
            break;
        }
        tail_w += gw;
        tail_start = idx;
    }
    let tail: String = graphemes[tail_start..].concat();
    format!("{head}{ellipsis}{tail}")
}

pub fn shorten_with(directory: &str, room: usize, overflow: &str) -> String {
    let clean = one_line(directory);
    let collapsed = short_dir(&clean, usize::MAX, overflow);
    if measure(&collapsed) <= room {
        return collapsed;
    }
    if room == 0 {
        return String::new();
    }
    let sep = if collapsed.contains('\\') && !collapsed.contains('/') {
        '\\'
    } else {
        '/'
    };
    let parts: Vec<&str> = collapsed
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let mut best = parts
        .last()
        .map_or_else(String::new, |part| (*part).to_owned());
    if measure(&best) > room {
        return if room < measure(overflow) {
            String::new()
        } else {
            fit_end(&best, room, overflow)
        };
    }
    for part in parts.iter().rev().skip(1) {
        let candidate = format!("{part}{sep}{best}");
        if measure(&candidate) > room {
            break;
        }
        best = candidate;
    }
    best
}

pub fn duration(milliseconds: f64) -> String {
    if !milliseconds.is_finite() || milliseconds < 0.0 {
        return "0s".to_owned();
    }
    let seconds = milliseconds / 1000.0;
    if seconds < 0.05 {
        return "0.0s".to_owned();
    }
    if seconds < 10.0 {
        return format!("{seconds:.1}s");
    }
    let seconds = seconds.round() as u64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m{:02}s", seconds % 60);
    }
    format!("{}h{:02}m", minutes / 60, minutes % 60)
}

pub fn format_duration_ms(milliseconds: u64) -> String {
    duration(milliseconds as f64)
}

pub fn compact(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    if value < 999_950 {
        return format!("{:.1}k", value as f64 / 1_000.0).replace(".0k", "k");
    }
    format!("{:.1}M", value as f64 / 1_000_000.0).replace(".0M", "M")
}

#[derive(Debug, Clone, Copy)]
struct Cluster<'a> {
    text: &'a str,
    style: Style,
    width: usize,
    whitespace: bool,
    cursor: bool,
}

fn trim_leading(clusters: &mut Vec<Cluster<'_>>) {
    let leading = clusters
        .iter()
        .take_while(|cluster| {
            cluster.whitespace
                && !cluster.cursor
                && !cluster.style.add_modifier.contains(Modifier::REVERSED)
        })
        .count();
    clusters.drain(..leading);
}

fn trim_trailing(clusters: &mut Vec<Cluster<'_>>) {
    while clusters.last().is_some_and(|cluster| {
        cluster.whitespace
            && !cluster.cursor
            && !cluster.style.add_modifier.contains(Modifier::REVERSED)
    }) {
        clusters.pop();
    }
}

fn push_line(
    lines: &mut Vec<Line<'static>>,
    clusters: Vec<Cluster<'_>>,
    cursor_row: &mut Option<usize>,
) {
    if clusters.iter().any(|cluster| cluster.cursor) {
        *cursor_row = Some(lines.len());
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for cluster in clusters {
        if let Some(last) = spans.last_mut()
            && last.style == cluster.style
        {
            last.content.to_mut().push_str(cluster.text);
            continue;
        }
        spans.push(Span::styled(cluster.text.to_owned(), cluster.style));
    }
    if let Some(last) = spans.last_mut()
        && !last.style.add_modifier.contains(Modifier::REVERSED)
    {
        let trimmed = last.content.trim_end_matches(' ').len();
        if trimmed != last.content.len() {
            last.content.to_mut().truncate(trimmed);
        }
        if last.content.is_empty() {
            spans.pop();
        }
    }
    lines.push(Line::from(spans));
}

pub fn rule_line(width: u16, theme: Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let border = theme.composer_border();
    if width == 1 {
        return Line::from(Span::styled(theme.rule(1), border));
    }
    let [left, right, _, _] = theme.corners();
    Line::from(Span::styled(
        format!("{left}{}{right}", theme.rule(width - 2)),
        border,
    ))
}

pub fn titled_rule(title: &str, width: u16, theme: Theme) -> Line<'static> {
    if width < 6 {
        return rule_line(width, theme);
    }
    let [left, right, _, _] = theme.corners();
    let title_room = usize::from(width - 5);
    let title = fit_end(&one_line(title), title_room, theme.overflow());
    let rest = usize::from(width).saturating_sub(measure(&title) + 5);
    let border = theme.composer_border();
    Line::from(vec![
        Span::styled(format!("{left}{} ", theme.rule(1)), border),
        Span::styled(
            title,
            theme.style(Role::Primary).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {}{right}", theme.rule(u16::try_from(rest).unwrap_or(0))),
            border,
        ),
    ])
}

pub fn latest_rule(below: usize, width: u16, theme: Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let Some(label) = latest_label(below, width, theme) else {
        return clip_line(rule_line(width, theme), width, theme);
    };
    let [left, right, _, _] = theme.corners();
    let label_width = u16::try_from(measure(&label)).unwrap_or(width);
    let rest = width.saturating_sub(3 + label_width);
    let border = theme.composer_border();
    Line::from(vec![
        Span::styled(format!("{left}{}", theme.rule(1)), border),
        Span::styled(label, theme.style(Role::ComposerText)),
        Span::styled(format!("{}{right}", theme.rule(rest)), border),
    ])
}

fn latest_label(below: usize, width: u16, theme: Theme) -> Option<String> {
    [
        format!(" {} {below} rows below  latest (end) ", theme.down()),
        format!(" {below} rows below  latest "),
        " latest (end) ".to_owned(),
        " latest ".to_owned(),
        "end".to_owned(),
    ]
    .into_iter()
    .find(|label| measure(label) + 3 <= usize::from(width))
}

pub fn composer_bottom(width: u16, theme: Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let border = theme.composer_border();
    if width == 1 {
        return Line::from(Span::styled(theme.rule(1), border));
    }
    let [_, _, left, right] = theme.corners();
    Line::from(Span::styled(
        format!("{left}{}{right}", theme.rule(width - 2)),
        border,
    ))
}

pub fn composer_row(line: &Line<'static>, width: u16, theme: Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    if width < COMPOSER_INSET {
        return clip_line(line.clone(), width, theme);
    }
    let border = theme.composer_border();
    let inner = width - COMPOSER_INSET;
    if inner == 0 {
        return Line::from(Span::styled(
            format!("{}  {}", theme.vertical(), theme.vertical()),
            border,
        ));
    }
    let content = clip_line(line.clone(), inner, theme);
    let pad = usize::from(inner).saturating_sub(measured(&content));
    let mut spans = vec![Span::styled(format!("{} ", theme.vertical()), border)];
    spans.extend(content.spans);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(format!(" {}", theme.vertical()), border));
    Line::from(spans)
}

pub fn border_notice(text: &str, error: bool, room: u16, theme: Theme) -> Option<Line<'static>> {
    let text = theme.chrome_text(&one_line(text)).into_owned();
    if room == 0 || text.is_empty() {
        return None;
    }
    let role = if error {
        Role::FeedbackError
    } else {
        Role::Info
    };
    let mut line = clip_line(
        Line::from(Span::styled(text, theme.style(role))),
        room,
        theme,
    );
    line.spans.insert(0, Span::raw(" "));
    line.spans.push(Span::raw(" "));
    Some(line)
}

fn styled_key_hints_sep(pairs: &[(String, &str)], sep: &str, theme: Theme) -> Line<'static> {
    let mut spans = Vec::with_capacity(pairs.len() * 3);
    for (idx, (key, action)) in pairs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw(sep.to_owned()));
        }
        spans.push(Span::styled(key.clone(), theme.style(Role::Dim)));
        if !action.is_empty() {
            spans.push(Span::styled(format!(" {action}"), theme.style(Role::Faint)));
        }
    }
    Line::from(spans)
}

pub fn fit_key_hints(pairs: &[(String, &str)], width: u16, theme: Theme) -> Line<'static> {
    if width == 0 || pairs.is_empty() {
        return Line::default();
    }
    let limit = usize::from(width);
    let mut kept: Vec<(String, &str)> = pairs.to_vec();
    loop {
        for sep in ["   ", "  ", " "] {
            let line = styled_key_hints_sep(&kept, sep, theme);
            if measured(&line) <= limit {
                return line;
            }
        }
        if kept.len() <= 1 {
            return clip_line(styled_key_hints_sep(&kept, " ", theme), width, theme);
        }
        let drop_at = kept
            .iter()
            .rposition(|(key, _)| !key.starts_with("enter") && key != "esc")
            .unwrap_or(0);
        kept.remove(drop_at);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Model,
    Replay,
    Paste,
    Waiting,
    Permissions,
    Place,
    Expanded,
    Turns,
    Requests,
    Files,
}

impl SegmentKind {
    fn is_primary(self) -> bool {
        matches!(
            self,
            Self::Model | Self::Replay | Self::Paste | Self::Waiting
        )
    }

    fn is_right(self) -> bool {
        matches!(self, Self::Turns | Self::Requests | Self::Files)
    }

    fn drop_rank(self) -> u8 {
        match self {
            Self::Files => 1,
            Self::Place => 2,
            Self::Requests => 3,
            Self::Turns => 4,
            Self::Permissions => 5,
            Self::Expanded => 6,
            Self::Model | Self::Replay | Self::Paste | Self::Waiting => 10,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StatusInput<'a> {
    pub model: Option<&'a str>,
    pub workspace: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub permissions: Option<&'a str>,
    pub replay: Option<&'a str>,
    pub turn: u64,
    pub max_turns: Option<u64>,
    pub requests: u64,
    pub max_requests: Option<u64>,
    pub files: usize,
    pub awaiting: bool,
    pub expanded: bool,
    pub paste: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    kind: SegmentKind,
    text: String,
    role: Role,
}

impl Segment {
    fn new(kind: SegmentKind, text: impl Into<String>, role: Role) -> Self {
        Self {
            kind,
            text: text.into(),
            role,
        }
    }
}

fn status_segments(input: &StatusInput<'_>, narrow: bool, theme: Theme) -> Vec<Segment> {
    let overflow = theme.overflow();
    let mut segments = Vec::new();
    if let Some(model) = input.model.filter(|m| !m.trim().is_empty()) {
        let name = if narrow && !model.contains(' ') {
            model.rsplit('/').next().unwrap_or(model)
        } else {
            model
        };
        segments.push(Segment::new(
            SegmentKind::Model,
            one_line(name),
            Role::Primary,
        ));
    }
    if let Some(replay) = input.replay.filter(|r| !r.trim().is_empty()) {
        segments.push(Segment::new(
            SegmentKind::Replay,
            one_line(replay),
            Role::Info,
        ));
    }
    if input.paste {
        segments.push(Segment::new(
            SegmentKind::Paste,
            "paste mode",
            Role::Attention,
        ));
    }
    if input.awaiting {
        segments.push(Segment::new(
            SegmentKind::Waiting,
            "awaiting approval",
            Role::Waiting,
        ));
    }
    if let Some(perms) = input.permissions.filter(|p| !p.trim().is_empty()) {
        let clean = one_line(perms);
        let role = if clean.eq_ignore_ascii_case("auto") {
            Role::ModeOn
        } else {
            Role::Dim
        };
        segments.push(Segment::new(SegmentKind::Permissions, clean, role));
    }
    if let Some(workspace) = input.workspace.filter(|w| !w.trim().is_empty()) {
        let place = match input.branch.filter(|b| !b.trim().is_empty()) {
            Some(branch) => format!(
                "{} {}",
                shorten_with(workspace, 32, overflow),
                one_line(branch)
            ),
            None => shorten_with(workspace, 40, overflow),
        };
        segments.push(Segment::new(SegmentKind::Place, place, Role::Faint));
    }
    if input.expanded {
        segments.push(Segment::new(
            SegmentKind::Expanded,
            "calls expanded",
            Role::Dim,
        ));
    }
    if input.turn > 0 {
        let text = match input.max_turns {
            Some(max) => format!("turn {}/{max}", input.turn),
            None => format!("turn {}", input.turn),
        };
        segments.push(Segment::new(SegmentKind::Turns, text, Role::Dim));
    }
    if input.requests > 0 {
        let text = match input.max_requests {
            Some(max) => format!("{}/{max} req", input.requests),
            None => format!("{} req", input.requests),
        };
        segments.push(Segment::new(SegmentKind::Requests, text, Role::Dim));
    }
    if input.files > 0 {
        let text = format!(
            "{} file{}",
            input.files,
            if input.files == 1 { "" } else { "s" }
        );
        segments.push(Segment::new(SegmentKind::Files, text, Role::Faint));
    }
    segments
}

fn render_segments(segments: &[Segment], theme: Theme) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", theme.style(Role::Faint)));
        }
        spans.push(Span::styled(
            segment.text.clone(),
            theme.style(segment.role),
        ));
    }
    Line::from(spans)
}

fn fit_status_segments(input: &StatusInput<'_>, width: u16, theme: Theme) -> Vec<Segment> {
    let narrow = width < NARROW_WIDTH;
    let mut segments = status_segments(input, narrow, theme);
    if narrow {
        segments.retain(|segment| {
            segment.kind.is_primary()
                || matches!(
                    segment.kind,
                    SegmentKind::Expanded | SegmentKind::Turns | SegmentKind::Requests
                )
        });
    }
    let total_width = |segs: &[Segment]| -> usize {
        let has_left = segs.iter().any(|s| !s.kind.is_right());
        let has_right = segs.iter().any(|s| s.kind.is_right());
        let gap = if has_left && has_right { 2 } else { 0 };
        let left_w: usize = segs
            .iter()
            .filter(|s| !s.kind.is_right())
            .enumerate()
            .map(|(i, s)| measure(&s.text) + if i > 0 { 2 } else { 0 })
            .sum();
        let right_w: usize = segs
            .iter()
            .filter(|s| s.kind.is_right())
            .enumerate()
            .map(|(i, s)| measure(&s.text) + if i > 0 { 2 } else { 0 })
            .sum();
        left_w + gap + right_w
    };
    loop {
        let used = total_width(&segments);
        if used <= usize::from(width) {
            return segments;
        }
        let Some(next) = segments
            .iter()
            .filter(|segment| !segment.kind.is_primary())
            .min_by_key(|segment| segment.kind.drop_rank())
            .map(|segment| segment.kind)
        else {
            let Some(at) = segments
                .iter()
                .position(|segment| segment.kind == SegmentKind::Model)
                .or_else(|| (!segments.is_empty()).then_some(0))
            else {
                return segments;
            };
            let excess = used - usize::from(width);
            let prev = measure(&segments[at].text);
            let room = prev.saturating_sub(excess);
            if room == 0 {
                segments.remove(at);
            } else {
                let fitted = fit_end(&segments[at].text, room, theme.overflow());
                if fitted.is_empty() || measure(&fitted) >= prev {
                    segments.remove(at);
                } else {
                    segments[at].text = fitted;
                }
            }
            continue;
        };
        segments.retain(|segment| segment.kind != next);
    }
}

pub fn status_line(input: &StatusInput<'_>, width: u16, theme: Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let (right, left): (Vec<_>, Vec<_>) = fit_status_segments(input, width, theme)
        .into_iter()
        .partition(|segment| segment.kind.is_right());
    if right.is_empty() {
        return clip_line(render_segments(&left, theme), width, theme);
    }
    let right_line = render_segments(&right, theme);
    let right_width = measured(&right_line).min(usize::from(width));
    let room = usize::from(width).saturating_sub(right_width);
    if room <= 1 {
        return clip_line(right_line, width, theme);
    }
    let mut line = clip_line(
        render_segments(&left, theme),
        u16::try_from(room - 1).unwrap_or(u16::MAX),
        theme,
    );
    let padding = room.saturating_sub(measured(&line));
    line.spans.push(Span::raw(" ".repeat(padding)));
    line.spans.extend(right_line.spans);
    clip_line(line, width, theme)
}

#[cfg(test)]
mod tests {
    use super::{
        StatusInput, composer_bottom, composer_row, duration, expand_tabs, fit_key_hints,
        latest_rule, measure, measured, one_line, rule_line, short_dir_with_home, status_line,
        titled_rule, viewport_layout, wrap_spans,
    };
    use crate::theme::{ColorTier, GlyphTier, Theme};
    use ratatui::layout::Rect;
    use ratatui::text::{Line, Span};

    #[test]
    fn sanitise_and_tabs_work() {
        assert_eq!(one_line("  a\u{1b}[31m\n\n b\t c\u{1b}[0m "), "a b  c");
        assert_eq!(expand_tabs("a\tb\n\tc"), "a   b\n    c");
    }

    #[test]
    fn viewport_layout_never_overflows_small_or_large_heights() {
        for height in 0..=30 {
            for prompt in [0, 1, 3, 10] {
                for live in [false, true] {
                    let area = Rect::new(0, 0, 80, height);
                    let view = viewport_layout(area, prompt, live);
                    assert!(view.status.bottom() <= area.bottom());
                    assert!(view.bottom.bottom() <= view.status.y);
                    assert!(view.prompt.bottom() <= view.bottom.y);
                    assert!(view.rule.bottom() <= view.prompt.y);
                    assert!(view.live.bottom() <= view.rule.y);
                    assert!(view.tail.bottom() <= view.live.y);
                }
            }
        }
    }

    #[test]
    fn short_dir_collapses_home_and_respects_display_width() {
        assert_eq!(
            short_dir_with_home("/Users/demo/repos/app", Some("/Users/demo"), 30, "→"),
            "~/repos/app"
        );
        let cjk = "/tmp/日本語ディレクトリ名テストテスト";
        for max in [0usize, 1, 2, 3, 4, 6, 10, 16, 24] {
            let out = short_dir_with_home(cjk, None, max, "→");
            assert!(measure(&out) <= max, "max={max}: {out:?}");
        }
    }

    #[test]
    fn composer_chrome_renders_blocks_and_ascii() {
        let blocks = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        assert_eq!(rule_line(6, blocks).to_string(), "╭────╮");
        assert_eq!(composer_bottom(6, blocks).to_string(), "╰────╯");
        assert_eq!(
            titled_rule("shell", 14, blocks).to_string(),
            "╭─ shell ────╮"
        );
        assert_eq!(
            composer_row(&Line::from("hi"), 10, blocks).to_string(),
            "│ hi     │"
        );
        assert!(
            latest_rule(5, 40, blocks)
                .to_string()
                .contains("5 rows below")
        );

        let ascii = Theme::new(ColorTier::Mono, GlyphTier::Ascii);
        assert_eq!(rule_line(6, ascii).to_string(), "+----+");
        assert_eq!(composer_bottom(6, ascii).to_string(), "+----+");
        assert_eq!(
            composer_row(&Line::from("hi"), 10, ascii).to_string(),
            "| hi     |"
        );
    }

    #[test]
    fn status_line_prioritizes_and_fits_width() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let input = StatusInput {
            model: Some("typesafe/jev-v1"),
            workspace: Some("/Users/demo/repos/jev-code"),
            branch: Some("main"),
            permissions: Some("ask"),
            turn: 2,
            max_turns: Some(20),
            requests: 14,
            files: 3,
            expanded: true,
            ..StatusInput::default()
        };
        let wide = status_line(&input, 120, theme);
        let wide_text = wide.to_string();
        assert!(wide_text.contains("typesafe/jev-v1"), "{wide_text}");
        assert!(wide_text.contains("calls expanded"), "{wide_text}");
        assert!(wide_text.contains("turn 2/20"), "{wide_text}");
        assert!(measured(&wide) <= 120);

        let narrow = status_line(&input, 36, theme);
        assert!(measured(&narrow) <= 36);
        assert!(narrow.to_string().contains("jev-v1"));
    }

    #[test]
    fn wrap_spans_and_duration_and_hints_format_cleanly() {
        let rows = wrap_spans(&[Span::raw("alpha beta gamma delta")], 11);
        let text: Vec<String> = rows.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["alpha beta", "gamma delta"]);
        assert_eq!(duration(40.0), "0.0s");
        assert_eq!(duration(1_250.0), "1.2s");
        assert_eq!(duration(65_000.0), "1m05s");

        let theme = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        let hints = fit_key_hints(
            &[
                ("↑↓".to_owned(), "select"),
                ("1-3".to_owned(), "choose"),
                ("enter".to_owned(), "confirm"),
                ("esc".to_owned(), "deny"),
            ],
            60,
            theme,
        );
        assert_eq!(
            hints.to_string(),
            "↑↓ select   1-3 choose   enter confirm   esc deny"
        );
    }
}
