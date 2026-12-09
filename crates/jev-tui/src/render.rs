use crate::banner::shimmer;
use crate::diff;
use crate::highlight::Highlighter;
use crate::layout::{
    blank, clean, clip_line, duration, expand_tabs, format_duration_ms, grapheme_width, measure,
    one_line, sanitise, wrap_spans, wrap_text,
};
use crate::markdown::{self, PROSE_WIDTH};
use crate::theme::{Role, Theme};
use jev_core::transcript::{
    Body, Decision, Item, Live, OUTPUT_LINES, Summary, Tone, ToolItem, ToolStatus, Transcript,
    decision_head, live_phase, pct,
};
use jev_core::types::RunStatus;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub const GUTTER: u16 = 1;
pub const INDENT: u16 = 2;
pub const HANG: u16 = 4;
pub const LIVE_LINES: usize = 8;

const OUTPUT_COMPACT: usize = 3;
const SOURCE_COMPACT: usize = 8;
const PATH_COMPACT: usize = 8;
const EXPANDED_LINES: usize = 200;
const SHOWN_DURATION_MS: u64 = 100;

#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub theme: Theme,
    pub width: u16,
    pub now_ms: f64,
    pub expanded: bool,
}

impl Ctx {
    pub fn new(theme: Theme, width: u16, now_ms: f64, expanded: bool) -> Self {
        Self {
            theme,
            width: width.max(8),
            now_ms,
            expanded,
        }
    }

    fn inner_width(self) -> u16 {
        self.width.saturating_sub(GUTTER).max(1)
    }

    fn style(self, role: Role) -> Style {
        self.theme.style(role)
    }
}

pub fn plural(count: impl Into<u64>, noun: &str) -> String {
    let count = count.into();
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

fn indent(lines: Vec<Line<'static>>, columns: u16) -> Vec<Line<'static>> {
    if columns == 0 {
        return lines;
    }
    let pad = " ".repeat(usize::from(columns));
    lines
        .into_iter()
        .map(|line| {
            if blank(&line) {
                return line;
            }
            let mut spans = vec![Span::raw(pad.clone())];
            spans.extend(line.spans);
            Line::from(spans).style(line.style)
        })
        .collect()
}

fn attach_elbow(lines: &mut [Line<'static>], theme: Theme) {
    let Some(first) = lines.first_mut() else {
        return;
    };
    if let Some(lead) = first.spans.first_mut() {
        let drop = usize::from(HANG);
        if lead.content.len() >= drop && lead.content.as_bytes()[..drop].iter().all(|b| *b == b' ')
        {
            lead.content = lead.content[drop..].to_owned().into();
            if lead.content.is_empty() {
                first.spans.remove(0);
            }
        }
    }
    first.spans.insert(
        0,
        Span::styled(format!("  {} ", theme.elbow()), theme.style(Role::Faint)),
    );
}

fn is_shell(name: &str) -> bool {
    matches!(name, "bash" | "shell")
}

fn status_glyph_role(status: ToolStatus, now_ms: f64, theme: Theme) -> (&'static str, Role) {
    match status {
        ToolStatus::Pending => (theme.pending_circle(), Role::Faint),
        ToolStatus::Awaiting => (theme.dotted(), Role::Waiting),
        ToolStatus::Generating | ToolStatus::Running => (theme.spinner(now_ms), Role::Running),
        ToolStatus::Done => (theme.check(), Role::Done),
        ToolStatus::Failed | ToolStatus::Denied => (theme.cross(), Role::Failed),
    }
}

pub fn header(card: &ToolItem, ctx: Ctx) -> Line<'static> {
    let width = ctx.inner_width();
    let theme = ctx.theme;
    let active = matches!(card.status, ToolStatus::Running | ToolStatus::Generating);
    let (glyph, role) = status_glyph_role(card.status, ctx.now_ms, theme);
    let mut spans = vec![Span::styled(format!("{glyph} "), ctx.style(role))];

    let tool_name = theme.chrome_text(&one_line(&card.tool)).into_owned();
    if active {
        spans.extend(shimmer(&tool_name, ctx.now_ms, theme));
    } else if card.status == ToolStatus::Awaiting {
        spans.push(Span::styled(tool_name, ctx.style(Role::Waiting)));
    } else {
        spans.push(Span::styled(
            tool_name,
            ctx.style(Role::Primary).add_modifier(Modifier::BOLD),
        ));
    }

    let target = theme.chrome_text(&one_line(&card.target)).into_owned();
    if !target.is_empty() {
        spans.push(Span::raw(" "));
        if is_shell(&card.tool) {
            spans.push(Span::styled(
                "$ ",
                ctx.style(Role::CommandPrompt).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(target, ctx.style(Role::Code)));
        } else {
            spans.push(Span::styled(target, ctx.style(Role::Dim)));
        }
    }

    if let Some(Body::Diff { hunk, .. }) = &card.body {
        let (added, removed) = diff::diff_stats(hunk);
        if added > 0 || removed > 0 {
            spans.push(Span::styled(
                format!(" +{added}"),
                ctx.style(Role::DiffAdded),
            ));
            spans.push(Span::styled(
                format!(" {}{removed}", theme.minus()),
                ctx.style(Role::DiffRemoved),
            ));
        }
    }

    match card.status {
        ToolStatus::Awaiting => {
            spans.push(Span::styled("  needs approval", ctx.style(Role::Waiting)));
        }
        ToolStatus::Denied => {
            spans.push(Span::styled("  denied", ctx.style(Role::Failed)));
        }
        ToolStatus::Failed if card.exit_code.is_none() => {
            spans.push(Span::styled("  failed", ctx.style(Role::Failed)));
        }
        _ => {}
    }

    if let Some(code) = card.exit_code
        && (code != 0 || ctx.expanded)
    {
        let code_role = if code == 0 { Role::Faint } else { Role::Failed };
        spans.push(Span::styled(format!("  exit {code}"), ctx.style(code_role)));
    }

    if let Some(ms) = card.duration_ms
        && (ms >= SHOWN_DURATION_MS || ctx.expanded)
    {
        spans.push(Span::styled(
            format!("  {}", format_duration_ms(ms)),
            ctx.style(Role::Faint),
        ));
    }

    if card.requests > 0 || ctx.expanded {
        spans.push(Span::styled(
            format!("  {} req", card.requests),
            ctx.style(Role::Faint),
        ));
    }

    clip_line(Line::from(spans), width, theme)
}

fn numbered_source(lines: &[String], first: usize, path: &str, ctx: Ctx) -> Vec<Line<'static>> {
    let width = ctx.inner_width();
    let pad = " ".repeat(usize::from(HANG));
    let mut highlighter = Highlighter::for_path(path, ctx.theme);
    let mut out: Vec<Line<'static>> = lines
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let mut spans = vec![
                Span::raw(pad.clone()),
                Span::styled(format!("{:>3}  ", first + index), ctx.style(Role::Faint)),
            ];
            spans.extend(highlighter.line(&clean(text)));
            clip_line(Line::from(spans), width, ctx.theme)
        })
        .collect();
    attach_elbow(&mut out, ctx.theme);
    out
}

fn more_row(count: usize, noun: &str, hint: Option<&str>, ctx: Ctx) -> Line<'static> {
    let mut text = format!(
        "{}+{}",
        " ".repeat(usize::from(HANG)),
        plural(count as u64, noun)
    );
    if let Some(hint) = hint
        && !hint.is_empty()
    {
        let flat = one_line(hint);
        let hint = ctx.theme.chrome_text(&flat);
        text.push_str(&format!("  {hint}"));
    }
    clip_line(
        Line::styled(text, ctx.style(Role::Faint)),
        ctx.inner_width(),
        ctx.theme,
    )
}

pub fn body(body: &Body, status: ToolStatus, ctx: Ctx) -> Vec<Line<'static>> {
    let width = ctx.inner_width();
    let theme = ctx.theme;
    match body {
        Body::Source {
            path,
            lines,
            remaining,
            hint,
        } => {
            if lines.is_empty() && *remaining == 0 {
                return Vec::new();
            }
            let limit = if ctx.expanded {
                EXPANDED_LINES
            } else {
                SOURCE_COMPACT
            };
            let shown = lines.len().min(limit);
            let mut out = numbered_source(&lines[..shown], 1, path, ctx);
            let omitted = remaining.saturating_add(lines.len().saturating_sub(shown));
            if omitted > 0 {
                out.push(more_row(omitted, "more line", Some(hint), ctx));
            }
            out
        }
        Body::Diff { hunk, .. } => {
            let limit = if ctx.expanded {
                diff::EXPANDED_LIMIT
            } else {
                diff::COMPACT_LIMIT
            };
            diff::render(hunk, !ctx.expanded, limit, width, theme)
        }
        Body::Output { lines, remaining } => {
            let filtered: Vec<&str> = lines
                .iter()
                .map(String::as_str)
                .filter(|line| ctx.expanded || !line.trim().is_empty())
                .collect();
            if filtered.is_empty() && *remaining == 0 {
                return Vec::new();
            }
            let limit = if ctx.expanded {
                EXPANDED_LINES
            } else {
                OUTPUT_COMPACT
            };
            let style = ctx.style(
                if matches!(status, ToolStatus::Failed | ToolStatus::Denied) {
                    Role::Failed
                } else {
                    Role::Dim
                },
            );
            let pad = " ".repeat(usize::from(HANG));
            let mut out = Vec::new();
            for line in filtered.iter().take(limit) {
                let text = theme
                    .chrome_text(&expand_tabs(&sanitise(line)))
                    .into_owned();
                if ctx.expanded {
                    out.extend(indent(
                        wrap_text(&text, width.saturating_sub(HANG).max(1), style),
                        HANG,
                    ));
                } else {
                    out.push(clip_line(
                        Line::styled(format!("{pad}{text}"), style),
                        width,
                        theme,
                    ));
                }
            }
            attach_elbow(&mut out, theme);
            let omitted = remaining.saturating_add(filtered.len().saturating_sub(limit));
            if omitted > 0 {
                out.push(more_row(omitted, "more line", None, ctx));
            }
            out
        }
        Body::Paths { paths, remaining } => {
            if paths.is_empty() && *remaining == 0 {
                return Vec::new();
            }
            let limit = if ctx.expanded {
                EXPANDED_LINES
            } else {
                PATH_COMPACT
            };
            let pad = " ".repeat(usize::from(HANG));
            let mut out: Vec<Line<'static>> = paths
                .iter()
                .take(limit)
                .map(|path| {
                    clip_line(
                        Line::styled(
                            format!("{pad}{}", theme.chrome_text(&one_line(path))),
                            ctx.style(Role::Dim),
                        ),
                        width,
                        theme,
                    )
                })
                .collect();
            attach_elbow(&mut out, theme);
            let omitted = remaining.saturating_add(paths.len().saturating_sub(limit));
            if omitted > 0 {
                out.push(more_row(omitted, "more file", None, ctx));
            }
            out
        }
    }
}

fn tool_inner(card: &ToolItem, ctx: Ctx) -> Vec<Line<'static>> {
    let mut out = vec![header(card, ctx)];
    if let Some(content) = &card.body {
        out.extend(body(content, card.status, ctx));
    }
    out
}

pub fn tool(card: &ToolItem, ctx: Ctx) -> Vec<Line<'static>> {
    indent(tool_inner(card, ctx), GUTTER)
}

fn decision_text(decision: &Decision, theme: Theme) -> String {
    let mut head = decision_head(decision);
    if let Some(first) = head.first_mut() {
        *first = theme.chrome_text(first).into_owned();
        if let Some(unit) = &decision.unit {
            *first = format!("{}  {first}", theme.chrome_text(&one_line(unit)));
        }
    }
    let alternatives: Vec<String> = decision
        .options
        .iter()
        .skip(1)
        .map(|option| {
            format!(
                "{} {}",
                theme.chrome_text(&one_line(&option.label)),
                pct(option.probability)
            )
        })
        .collect();
    if !alternatives.is_empty() {
        head.push(format!("alt {}", alternatives.join(", ")));
    }
    head.join("  ")
}

fn user_prompt(text: &str, ctx: Ctx) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    let width = ctx.inner_width();
    let mark = format!("{} ", theme.user_mark());
    let lead = measure(&mark);
    let available = width
        .min(PROSE_WIDTH)
        .saturating_sub(u16::try_from(lead).unwrap_or(2))
        .max(1);
    let hang = " ".repeat(lead);
    wrap_text(text, available, theme.user_style())
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let prefix = if index == 0 {
                Span::styled(mark.clone(), theme.style(Role::Faint))
            } else {
                Span::raw(hang.clone())
            };
            line.spans.insert(0, prefix);
            line
        })
        .collect()
}

fn tagged(glyph: &str, label: &str, text: &str, role: Role, ctx: Ctx) -> Line<'static> {
    let theme = ctx.theme;
    clip_line(
        Line::from(vec![
            Span::styled(format!("{glyph} "), ctx.style(role)),
            Span::styled(format!("{label}  "), ctx.style(Role::Dim)),
            Span::styled(
                theme.chrome_text(&one_line(text)).into_owned(),
                ctx.style(Role::Primary),
            ),
        ]),
        ctx.inner_width(),
        theme,
    )
}

fn item_inner(item: &Item, ctx: Ctx) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    let width = ctx.inner_width();
    match item {
        Item::Prompt(text) => user_prompt(text, ctx),
        Item::Resume(text) => vec![tagged(theme.flow(), "resume", text, Role::Info, ctx)],
        Item::Update(text) => vec![tagged(theme.arrow(), "update", text, Role::Info, ctx)],
        Item::Tool(card) => tool_inner(card, ctx),
        Item::Turn { turn, files, plan } => {
            let mut spans = vec![
                Span::styled(format!("{} ", theme.rule(2)), ctx.style(Role::Faint)),
                Span::styled(format!("turn {turn}"), ctx.style(Role::Dim)),
                Span::styled(
                    format!("  {}", plural(*files, "file")),
                    ctx.style(Role::Faint),
                ),
            ];
            let plan_line = theme
                .chrome_text(&one_line(plan.split('\n').next().unwrap_or_default()))
                .into_owned();
            if !plan_line.is_empty() {
                spans.push(Span::styled(
                    format!("  {plan_line}"),
                    ctx.style(Role::Faint),
                ));
            }
            vec![clip_line(Line::from(spans), width, theme)]
        }
        Item::Trace(decisions) => {
            let count = if decisions.is_empty() {
                "no decisions".to_owned()
            } else {
                plural(decisions.len() as u64, "decision")
            };
            let mut out = vec![clip_line(
                Line::from(vec![
                    Span::styled(format!("{} ", theme.check()), ctx.style(Role::Info)),
                    Span::styled(
                        "trace",
                        ctx.style(Role::Primary).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {count}"), ctx.style(Role::Faint)),
                ]),
                width,
                theme,
            )];
            let pad = " ".repeat(usize::from(HANG));
            let mut rows: Vec<Line<'static>> = decisions
                .iter()
                .map(|decision| {
                    let role = if decision.low_confidence {
                        Role::Warning
                    } else {
                        Role::Dim
                    };
                    clip_line(
                        Line::styled(
                            format!("{pad}{}", one_line(&decision_text(decision, theme))),
                            ctx.style(role),
                        ),
                        width,
                        theme,
                    )
                })
                .collect();
            attach_elbow(&mut rows, theme);
            out.extend(rows);
            out
        }
        Item::Summary(summary) => summary_inner(summary, ctx),
        Item::Note { text, tone } => note_inner(text, *tone, ctx),
    }
}

fn note_inner(text: &str, tone: Tone, ctx: Ctx) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    let width = ctx.inner_width();
    let cleaned = theme.chrome_text(&clean(text)).into_owned();
    match tone {
        Tone::Plain | Tone::Info => {
            let role = if tone == Tone::Plain {
                Role::Primary
            } else {
                Role::Dim
            };
            let style = ctx.style(role);
            let body_width = width.saturating_sub(INDENT).clamp(1, PROSE_WIDTH);
            let mut out = Vec::new();
            for logical in cleaned.split('\n') {
                if logical.is_empty() {
                    out.push(Line::default());
                    continue;
                }
                let leading_spaces = logical.bytes().take_while(|b| *b == b' ').count();
                let rest = &logical[leading_spaces..];
                if rest.is_empty() {
                    out.push(Line::default());
                    continue;
                }
                let lead_u16 = u16::try_from(leading_spaces).unwrap_or(0);
                let avail = body_width.saturating_sub(lead_u16).max(1);
                let prefix = " ".repeat(leading_spaces);
                for mut wrapped in wrap_spans(&[Span::styled(rest.to_owned(), style)], avail) {
                    if leading_spaces > 0 {
                        wrapped.spans.insert(0, Span::raw(prefix.clone()));
                    }
                    out.push(wrapped);
                }
            }
            indent(out, INDENT)
        }
        Tone::Warning | Tone::Error => {
            let (glyph, role) = if tone == Tone::Error {
                (theme.cross(), Role::FeedbackError)
            } else {
                (theme.check(), Role::Warning)
            };
            let style = ctx.style(role);
            let mark = format!("{glyph} ");
            let lead = measure(&mark);
            let available = width
                .min(PROSE_WIDTH)
                .saturating_sub(u16::try_from(lead).unwrap_or(2))
                .max(1);
            let hang = " ".repeat(lead);
            wrap_text(&cleaned, available, style)
                .into_iter()
                .enumerate()
                .map(|(index, mut line)| {
                    let prefix = if index == 0 {
                        Span::styled(mark.clone(), style)
                    } else {
                        Span::raw(hang.clone())
                    };
                    line.spans.insert(0, prefix);
                    line
                })
                .collect()
        }
    }
}

pub fn item(item: &Item, ctx: Ctx) -> Vec<Line<'static>> {
    indent(item_inner(item, ctx), GUTTER)
}

pub fn transcript_lines(items: &[Item], ctx: Ctx) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut prev_compact_tool = false;
    for entry in items {
        let rendered = item(entry, ctx);
        if rendered.is_empty() {
            continue;
        }
        let is_compact_tool = matches!(entry, Item::Tool(_)) && rendered.len() == 1;
        let pack = prev_compact_tool && is_compact_tool;
        if !out.is_empty() && !pack {
            out.push(Line::default());
        }
        out.extend(rendered);
        prev_compact_tool = is_compact_tool;
    }
    out
}

fn summary_inner(summary: &Summary, ctx: Ctx) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    let width = ctx.inner_width();
    let (glyph, role) = match summary.status {
        RunStatus::Completed => (theme.check(), Role::Done),
        RunStatus::Error => (theme.cross(), Role::Failed),
        RunStatus::Blocked | RunStatus::Limited | RunStatus::Cancelled => {
            (theme.check(), Role::Warning)
        }
    };
    let mut out = vec![clip_line(
        Line::from(vec![
            Span::styled(format!("{glyph} "), ctx.style(role)),
            Span::styled(
                summary.status.as_str().to_owned(),
                ctx.style(Role::Primary).add_modifier(Modifier::BOLD),
            ),
        ]),
        width,
        theme,
    )];

    for fact in &summary.facts {
        let fact = theme.chrome_text(&one_line(fact)).into_owned();
        out.push(clip_line(
            Line::styled(format!("  {fact}"), ctx.style(Role::Dim)),
            width,
            theme,
        ));
    }

    if summary.omitted > 0 {
        out.push(clip_line(
            Line::styled(
                format!(
                    "  +{} in the run log",
                    plural(summary.omitted as u64, "more outcome")
                ),
                ctx.style(Role::Faint),
            ),
            width,
            theme,
        ));
    }

    if !summary.reason.is_empty() {
        let reason_width = usize::from(width.saturating_sub(INDENT).max(8));
        let md = markdown::render(&summary.reason, theme, reason_width);
        if !md.is_empty() && (!summary.facts.is_empty() || summary.omitted > 0) {
            out.push(Line::default());
        }
        out.extend(indent(md, INDENT));
    }

    let budget = [
        format_duration_ms(summary.duration_ms),
        summary.limits.as_ref().map_or_else(
            || plural(summary.turns, "turn"),
            |limits| format!("{}/{} turns", summary.turns, limits.turns),
        ),
        summary.limits.as_ref().map_or_else(
            || plural(summary.requests, "request"),
            |limits| format!("{}/{} requests", summary.requests, limits.requests),
        ),
        format!(
            "{} tokens",
            summary.usage.input_tokens + summary.usage.output_tokens
        ),
        format!("run {}", theme.chrome_text(&one_line(&summary.run_id))),
    ];
    out.push(clip_line(
        Line::styled(format!("  {}", budget.join("  ")), ctx.style(Role::Faint)),
        width,
        theme,
    ));
    out
}

pub fn summary(summary: &Summary, ctx: Ctx) -> Vec<Line<'static>> {
    indent(summary_inner(summary, ctx), GUTTER)
}

pub fn live_item(live: &Live, ctx: Ctx) -> Vec<Line<'static>> {
    let theme = ctx.theme;
    let width = ctx.inner_width();
    if live.card.status == ToolStatus::Awaiting {
        return tool(&live.card, ctx);
    }
    let mut card = live.card.clone();
    if let Some(path) = &live.path {
        card.target.clone_from(path);
    }
    let mut out = vec![header(&card, ctx)];
    let max = if ctx.expanded {
        EXPANDED_LINES
    } else {
        LIVE_LINES
    };
    let output = live.output.strip_suffix('\n').unwrap_or(&live.output);
    if live.card.status == ToolStatus::Running && !output.is_empty() {
        let all: Vec<&str> = output.split('\n').collect();
        let cap = if ctx.expanded {
            EXPANDED_LINES
        } else {
            max.min(OUTPUT_LINES)
        };
        let start = all.len().saturating_sub(cap);
        let pad = " ".repeat(usize::from(HANG));
        let mut rows: Vec<Line<'static>> = all[start..]
            .iter()
            .map(|line| {
                clip_line(
                    Line::styled(
                        format!("{pad}{}", theme.chrome_text(&clean(line))),
                        ctx.style(Role::Dim),
                    ),
                    width,
                    theme,
                )
            })
            .collect();
        attach_elbow(&mut rows, theme);
        out.extend(rows);
    } else if let Some(source) = &live.source {
        let source = source.strip_suffix('\n').unwrap_or(source);
        let all: Vec<String> = source.split('\n').map(str::to_owned).collect();
        let start = all.len().saturating_sub(max);
        out.extend(numbered_source(
            &all[start..],
            start + 1,
            live.path.as_deref().unwrap_or_default(),
            ctx,
        ));
    }
    if let Some(search) = &live.search {
        let search = theme.chrome_text(&one_line(search)).into_owned();
        out.push(clip_line(
            Line::styled(
                format!("{}search  {search}", " ".repeat(usize::from(HANG))),
                ctx.style(Role::Faint),
            ),
            width,
            theme,
        ));
    }
    indent(out, GUTTER)
}

fn live_label(state: &Transcript, theme: Theme) -> (String, bool) {
    let Some(live) = &state.live else {
        return ("thinking".to_owned(), false);
    };
    if live.card.status == ToolStatus::Awaiting {
        return ("awaiting approval".to_owned(), true);
    }
    if let Some(decision) = &live.decision {
        let head: Vec<String> = decision_head(decision)
            .into_iter()
            .map(|part| theme.chrome_text(&part).into_owned())
            .collect();
        return (head.join("  "), false);
    }
    if let Some(grid) = &live.grid {
        return (
            format!(
                "grid  round {}  {}/{}",
                grid.round, grid.completed, grid.total
            ),
            false,
        );
    }
    (theme.chrome_text(&live_phase(live)).into_owned(), false)
}

pub fn working(
    state: &Transcript,
    running: bool,
    elapsed_ms: f64,
    width: u16,
    now_ms: f64,
    theme: Theme,
) -> Option<Line<'static>> {
    if !running && state.live.is_none() {
        return None;
    }
    let (label, waiting) = live_label(state, theme);
    let spinner_glyph = if waiting {
        theme.dotted()
    } else {
        theme.spinner(now_ms)
    };
    let spinner_style = if waiting {
        theme.style(Role::Waiting)
    } else if let Some(color) = theme.plasma_color(((now_ms.max(0.0) / 2800.0) % 1.0) as f32, 0.80)
    {
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    } else {
        theme.style(Role::Running).add_modifier(Modifier::BOLD)
    };
    let prefix = format!(" {spinner_glyph} ");
    let mut spans = vec![Span::styled(prefix.clone(), spinner_style)];
    let action_hint = if waiting { "esc deny" } else { "ctrl+c cancel" };
    let bare_tail = format!("{}  {action_hint}", duration(elapsed_ms));
    let label = one_line(&label);
    let tail = if label.is_empty() {
        bare_tail
    } else {
        let spaced_tail = format!("  {bare_tail}");
        let label_room = usize::from(width)
            .saturating_sub(measure(&prefix))
            .saturating_sub(measure(&spaced_tail));
        let overflow_width = grapheme_width(theme.overflow());
        if measure(&label) <= label_room || label_room > overflow_width {
            let room = u16::try_from(label_room).unwrap_or(u16::MAX);
            let clipped = if waiting {
                clip_line(
                    Line::from(Span::styled(label, theme.style(Role::Waiting))),
                    room,
                    theme,
                )
            } else {
                clip_line(Line::from(shimmer(&label, now_ms, theme)), room, theme)
            };
            spans.extend(clipped.spans);
            spaced_tail
        } else {
            bare_tail
        }
    };
    spans.push(Span::styled(tail, theme.style(Role::Faint)));
    Some(clip_line(Line::from(spans), width, theme))
}

#[cfg(test)]
mod tests {
    use super::{Ctx, item, transcript_lines, working};
    use crate::theme::{ColorTier, GlyphTier, Role, Theme};
    use jev_core::diff::diff_lines;
    use jev_core::transcript::{Body, Item, ToolItem, ToolStatus, Transcript};
    use ratatui::style::Modifier;

    fn sample_tool(name: &str, target: &str, body: Option<Body>) -> Item {
        Item::Tool(ToolItem {
            turn: 1,
            status: ToolStatus::Done,
            tool: name.to_owned(),
            target: target.to_owned(),
            body,
            started_ms: 0,
            duration_ms: Some(250),
            requests: 1,
            exit_code: None,
            host: false,
        })
    }

    #[test]
    fn prompt_renders_bold_orange_with_hanging_indent() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let ctx = Ctx::new(theme, 20, 0.0, false);
        let lines = item(&Item::Prompt("write a small hello script".to_owned()), ctx);
        assert!(lines.len() >= 2);
        assert!(lines[0].to_string().starts_with(" › "));
        assert!(lines[1].to_string().starts_with("   "));
        assert!(lines[0].spans.iter().any(|s| {
            s.style.fg == theme.fg(Role::Prompt) && s.style.add_modifier.contains(Modifier::BOLD)
        }));
    }

    #[test]
    fn compact_tool_packing_and_bash_prefix_and_diff_stats() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let ctx = Ctx::new(theme, 80, 0.0, false);
        let t1 = sample_tool("read_file", "a.rs", None);
        let t2 = sample_tool("read_file", "b.rs", None);
        let t3 = sample_tool(
            "bash",
            "cargo test",
            Some(Body::Output {
                lines: vec!["ok".to_owned()],
                remaining: 0,
            }),
        );
        let t4 = sample_tool(
            "edit_file",
            "a.rs",
            Some(Body::Diff {
                path: "a.rs".to_owned(),
                hunk: diff_lines("old\n", "new\n", 2),
            }),
        );
        let lines = transcript_lines(&[t1, t2, t3, t4], ctx);
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(text[0].contains("● read_file a.rs"), "{text:?}");
        assert!(text[1].contains("● read_file b.rs"), "{text:?}");
        assert_eq!(text[2], "");
        assert!(text[3].contains("● bash $ cargo test"), "{text:?}");
        assert!(text[4].contains("  ⎿ ok"), "{text:?}");
        let joined = text.join("\n");
        assert!(joined.contains("+1 −1"), "{joined}");
        assert!(!joined.contains(" · "), "{joined}");
    }

    #[test]
    fn working_strip_renders_shimmer_and_cancel_hint() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let state = Transcript::new();
        let line = working(&state, true, 1200.0, 60, 160.0, theme).expect("working line");
        let text = line.to_string();
        assert!(text.contains("thinking"), "{text}");
        assert!(text.contains("1.2s"), "{text}");
        assert!(text.contains("ctrl+c cancel"), "{text}");
    }
}
