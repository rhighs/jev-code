use crate::diff::{DiffKind, DiffLine, marker};
use crate::highlight::Highlighter;
use crate::layout::{clean, clip, clip_line, one_line, wrap};
use crate::markdown;
use crate::theme::{Glyph, Role, Theme};
use crate::transcript::{
    Body, Decision, Item, Live, OUTPUT_LINES, Summary, Tone, ToolItem, ToolStatus, Transcript,
    decision_head, pct,
};
use jev_core::types::RunStatus;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

pub const LIVE_LINES: usize = 8;

#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    pub theme: Theme,
    pub width: usize,
}

impl Ctx {
    pub fn new(theme: Theme, width: u16) -> Self {
        Self {
            theme,
            width: usize::from(width).max(8),
        }
    }

    fn style(self, role: Role) -> Style {
        self.theme.style(role)
    }

    fn glyph(self, glyph: Glyph) -> &'static str {
        self.theme.glyph(glyph)
    }

    fn fit(self, line: Line<'static>) -> Line<'static> {
        clip_line(line, self.width, self.glyph(Glyph::Ellipsis))
    }

    fn bar(self, mut spans: Vec<Span<'static>>) -> Line<'static> {
        let mut line = vec![Span::styled(
            format!("  {} ", self.glyph(Glyph::Bar)),
            self.style(Role::Border),
        )];
        line.append(&mut spans);
        self.fit(Line::from(line))
    }
}

pub fn plural(count: impl Into<u64>, noun: &str) -> String {
    let count = count.into();
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

pub fn duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    if ms < 60_000 {
        return format!("{:.1} s", ms as f64 / 1000.0);
    }
    format!("{} min {:.1} s", ms / 60_000, (ms % 60_000) as f64 / 1000.0)
}

fn status_glyph(status: ToolStatus) -> Glyph {
    match status {
        ToolStatus::Pending => Glyph::Pending,
        ToolStatus::Awaiting => Glyph::Awaiting,
        ToolStatus::Generating => Glyph::Generating,
        ToolStatus::Running => Glyph::Running,
        ToolStatus::Done => Glyph::Done,
        ToolStatus::Failed => Glyph::Failed,
        ToolStatus::Denied => Glyph::Denied,
    }
}

fn status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::Awaiting => "needs approval",
        ToolStatus::Generating => "generating",
        ToolStatus::Running => "running",
        ToolStatus::Done => "",
        ToolStatus::Failed => "failed",
        ToolStatus::Denied => "denied",
    }
}

fn status_role(status: ToolStatus) -> Role {
    match status {
        ToolStatus::Pending => Role::Dim,
        ToolStatus::Awaiting => Role::Warning,
        ToolStatus::Generating | ToolStatus::Running => Role::Accent,
        ToolStatus::Done => Role::Success,
        ToolStatus::Failed | ToolStatus::Denied => Role::Error,
    }
}

pub fn header(card: &ToolItem, ctx: Ctx) -> Line<'static> {
    let mut facts: Vec<String> = Vec::new();
    let label = status_label(card.status);
    if !label.is_empty() {
        facts.push(label.to_owned());
    }
    if let Some(code) = card.exit_code {
        facts.push(format!("exit {code}"));
    }
    if let Some(ms) = card.duration_ms {
        facts.push(duration(ms));
    }
    facts.push(format!("{} req", card.requests));
    let role = status_role(card.status);
    let mut spans = vec![
        Span::styled(
            format!("{} ", ctx.glyph(status_glyph(card.status))),
            ctx.style(role),
        ),
        Span::styled(card.tool.clone(), ctx.style(Role::Strong)),
    ];
    let target = one_line(&card.target);
    if !target.is_empty() {
        spans.push(Span::styled(format!(" {target}"), ctx.style(Role::Primary)));
    }
    spans.push(Span::styled(
        format!(" · {}", facts.join(" · ")),
        ctx.style(Role::Dim),
    ));
    ctx.fit(Line::from(spans))
}

fn more(count: usize, noun: &str, hint: Option<&str>, ctx: Ctx) -> Line<'static> {
    let mut text = format!(
        "{} {}",
        ctx.glyph(Glyph::Ellipsis),
        plural(count as u64, noun)
    );
    if let Some(hint) = hint {
        text.push_str(&format!(" · {hint}"));
    }
    ctx.bar(vec![Span::styled(text, ctx.style(Role::Dim))])
}

fn numbered(lines: &[String], first: usize, path: &str, ctx: Ctx) -> Vec<Line<'static>> {
    let mut highlighter = Highlighter::for_path(path, ctx.theme);
    lines
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let mut spans = vec![Span::styled(
                format!("{:>3}  ", first + index),
                ctx.style(Role::Dim),
            )];
            spans.extend(highlighter.line(&clean(text)));
            ctx.bar(spans)
        })
        .collect()
}

pub fn diff_view(path: &str, hunk: &[DiffLine], ctx: Ctx) -> Vec<Line<'static>> {
    let mut highlighter = Highlighter::for_path(path, ctx.theme);
    hunk.iter()
        .map(|line| {
            let text = clean(&line.text);
            let role = match line.kind {
                DiffKind::Add => Role::DiffAdd,
                DiffKind::Remove => Role::DiffRemove,
                DiffKind::Context | DiffKind::Skip => Role::Dim,
            };
            let mark = match line.kind {
                DiffKind::Skip => ctx.glyph(Glyph::Ellipsis),
                kind => marker(kind),
            };
            let mut spans = vec![Span::styled(format!("{mark} "), ctx.style(role))];
            match line.kind {
                DiffKind::Skip => spans.push(Span::styled(text, ctx.style(Role::Dim))),
                DiffKind::Context => spans.extend(highlighter.line(&text)),
                DiffKind::Add | DiffKind::Remove => {
                    let tint = ctx.theme.fg(role);
                    spans.extend(highlighter.line(&text).into_iter().map(|span| {
                        let style = if ctx.theme.color_tier() == crate::theme::ColorTier::TrueColor
                            || ctx.theme.color_tier() == crate::theme::ColorTier::Ansi256
                        {
                            span.style
                        } else {
                            Style::default().fg(tint.unwrap_or_default())
                        };
                        Span::styled(span.content, style)
                    }));
                }
            }
            ctx.bar(spans)
        })
        .collect()
}

pub fn body(body: &Body, ctx: Ctx) -> Vec<Line<'static>> {
    match body {
        Body::Source {
            path,
            lines,
            remaining,
            hint,
        } => {
            let mut out = numbered(lines, 1, path, ctx);
            if *remaining > 0 {
                out.push(more(*remaining, "more line", Some(hint), ctx));
            }
            out
        }
        Body::Diff { path, hunk } => diff_view(path, hunk, ctx),
        Body::Output { lines, remaining } => {
            let mut out: Vec<Line<'static>> = lines
                .iter()
                .map(|line| ctx.bar(vec![Span::styled(clean(line), ctx.style(Role::Primary))]))
                .collect();
            if *remaining > 0 {
                out.push(more(*remaining, "more line", None, ctx));
            }
            out
        }
        Body::Paths { paths, remaining } => {
            let mut out: Vec<Line<'static>> = paths
                .iter()
                .map(|path| ctx.bar(vec![Span::styled(one_line(path), ctx.style(Role::Primary))]))
                .collect();
            if *remaining > 0 {
                out.push(more(*remaining, "more file", None, ctx));
            }
            out
        }
    }
}

pub fn tool(card: &ToolItem, ctx: Ctx) -> Vec<Line<'static>> {
    let mut out = vec![header(card, ctx)];
    if let Some(content) = &card.body {
        out.extend(body(content, ctx));
    }
    out
}

fn decision_text(decision: &Decision) -> String {
    let mut head = decision_head(decision);
    if let Some(unit) = &decision.unit
        && let Some(first) = head.first_mut()
    {
        *first = format!("{unit} · {first}");
    }
    let alternatives: Vec<String> = decision
        .options
        .iter()
        .skip(1)
        .map(|option| format!("{} {}", option.label, pct(option.probability)))
        .collect();
    if !alternatives.is_empty() {
        head.push(format!("alt {}", alternatives.join(", ")));
    }
    head.join(" · ")
}

fn tagged(glyph: Glyph, label: &str, text: &str, role: Role, ctx: Ctx) -> Line<'static> {
    ctx.fit(Line::from(vec![
        Span::styled(format!("{} {label} · ", ctx.glyph(glyph)), ctx.style(role)),
        Span::styled(one_line(text), ctx.style(Role::Primary)),
    ]))
}

pub fn item(item: &Item, ctx: Ctx) -> Vec<Line<'static>> {
    match item {
        Item::Prompt(text) => {
            let text = clean(text);
            let mut parts = text.split('\n');
            let first = parts.next().unwrap_or_default();
            let mut out = wrap(
                Line::from(vec![
                    Span::styled(
                        format!("{} ", ctx.glyph(Glyph::Prompt)),
                        ctx.style(Role::Accent),
                    ),
                    Span::styled(first.to_owned(), ctx.style(Role::Prompt)),
                ]),
                ctx.width,
            );
            for rest in parts {
                out.extend(wrap(
                    Line::from(Span::styled(format!("  {rest}"), ctx.style(Role::Prompt))),
                    ctx.width,
                ));
            }
            out
        }
        Item::Resume(text) => vec![tagged(Glyph::Resume, "resume", text, Role::Accent, ctx)],
        Item::Update(text) => vec![tagged(Glyph::Update, "update", text, Role::Accent, ctx)],
        Item::Tool(card) => tool(card, ctx),
        Item::Turn { turn, files, plan } => {
            let rule = ctx.glyph(Glyph::Rule).repeat(2);
            let mut text = format!("{rule} turn {turn} · {}", plural(*files, "file"));
            let plan = one_line(plan.split('\n').next().unwrap_or_default());
            if !plan.is_empty() {
                text.push_str(&format!(" · plan: {plan}"));
            }
            vec![ctx.fit(Line::styled(text, ctx.style(Role::Dim)))]
        }
        Item::Trace(decisions) => {
            let title = if decisions.is_empty() {
                "trace · no decisions".to_owned()
            } else {
                format!("trace · {}", plural(decisions.len() as u64, "decision"))
            };
            let mut out = vec![Line::styled(title, ctx.style(Role::Strong))];
            out.extend(decisions.iter().map(|decision| {
                let role = if decision.low_confidence {
                    Role::Warning
                } else {
                    Role::Primary
                };
                ctx.fit(Line::styled(
                    format!("  {}", one_line(&decision_text(decision))),
                    ctx.style(role),
                ))
            }));
            out
        }
        Item::Summary(summary) => self::summary(summary, ctx),
        Item::Note { text, tone } => {
            let role = match tone {
                Tone::Plain => Role::Primary,
                Tone::Info => Role::Dim,
                Tone::Warning => Role::Warning,
                Tone::Error => Role::Error,
            };
            let style = ctx.style(role);
            clean(text)
                .split('\n')
                .flat_map(|line| wrap(Line::styled(line.to_owned(), style), ctx.width))
                .collect()
        }
    }
}

pub fn summary(summary: &Summary, ctx: Ctx) -> Vec<Line<'static>> {
    let budget = [
        duration(summary.duration_ms),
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
        format!("run {}", summary.run_id),
    ];
    let role = if summary.status == RunStatus::Completed {
        Role::Success
    } else {
        Role::Warning
    };
    let label = serde_json::to_value(summary.status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut out = vec![Line::styled(format!("[{label}]"), ctx.style(role))];
    let indent = |text: &str| {
        ctx.fit(Line::styled(
            format!("  {}", one_line(text)),
            ctx.style(Role::Primary),
        ))
    };
    out.extend(summary.facts.iter().map(|fact| indent(fact)));
    if summary.omitted > 0 {
        out.push(indent(&format!(
            "{} in the run log.",
            plural(summary.omitted as u64, "more outcome")
        )));
    }
    if !summary.reason.is_empty() {
        for line in markdown::render(&summary.reason, ctx.theme, ctx.width.saturating_sub(2)) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            out.push(Line::from(spans));
        }
    }
    out.push(ctx.fit(Line::styled(budget.join(" · "), ctx.style(Role::Dim))));
    out
}

pub fn strip(state: &Transcript, ctx: Ctx, frame: usize) -> Line<'static> {
    ctx.fit(Line::from(vec![
        Span::styled(
            format!("{} ", ctx.theme.spinner(frame)),
            ctx.style(Role::Accent),
        ),
        Span::styled(state.strip(), ctx.style(Role::Dim)),
    ]))
}

pub fn live(
    live: &Live,
    state: &Transcript,
    ctx: Ctx,
    max: usize,
    frame: usize,
) -> Vec<Line<'static>> {
    let strip = strip(state, ctx, frame);
    if live.card.status == ToolStatus::Awaiting {
        let mut out = tool(&live.card, ctx);
        out.push(strip);
        return out;
    }
    if max == 0 {
        return vec![strip];
    }
    let mut card = live.card.clone();
    if let Some(path) = &live.path {
        card.target.clone_from(path);
    }
    let mut out = vec![header(&card, ctx)];
    let output = live.output.strip_suffix('\n').unwrap_or(&live.output);
    if live.card.status == ToolStatus::Running && !output.is_empty() {
        let all: Vec<&str> = output.split('\n').collect();
        let start = all.len().saturating_sub(max.min(OUTPUT_LINES));
        out.extend(
            all[start..]
                .iter()
                .map(|line| ctx.bar(vec![Span::raw(clean(line))])),
        );
    } else if let Some(source) = &live.source {
        let source = source.strip_suffix('\n').unwrap_or(source);
        let all: Vec<String> = source.split('\n').map(str::to_owned).collect();
        let start = all.len().saturating_sub(max);
        out.extend(numbered(
            &all[start..],
            start + 1,
            live.path.as_deref().unwrap_or_default(),
            ctx,
        ));
    }
    if let Some(search) = &live.search {
        out.push(ctx.fit(Line::styled(
            format!("  search · {}", clip(&one_line(search), ctx.width, "")),
            ctx.style(Role::Dim),
        )));
    }
    out.push(strip);
    out
}
