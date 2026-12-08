use crate::diff::{self, DiffKind};
use crate::terminal_style::{self, display_text, fit_line, paint};
use crate::timing::format_duration;
use crate::transcript::{
    self, Body, Decision, Item, Live, OUTPUT_LINES, Summary, ToolItem, ToolStatus, Transcript,
};
use crate::types::RunStatus;

const LIVE_LINES: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderOpts {
    pub color: bool,
    pub width: Option<usize>,
}

fn plural(n: u64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

fn fit(text: &str, opts: RenderOpts, used: usize) -> String {
    opts.width.map_or_else(
        || display_text(text),
        |width| fit_line(text, width.saturating_sub(used).max(2)),
    )
}

fn dim(text: &str, opts: RenderOpts) -> String {
    paint(text, 2, opts.color)
}

fn bar(text: &str, opts: RenderOpts) -> String {
    format!("  {} {text}", dim("│", opts))
}

fn status(status: ToolStatus) -> (&'static str, &'static str, u8) {
    match status {
        ToolStatus::Pending => ("○", "pending", 2),
        ToolStatus::Awaiting => ("?", "needs approval", 33),
        ToolStatus::Generating => ("◔", "generating", 36),
        ToolStatus::Running => ("◐", "running", 36),
        ToolStatus::Done => ("✓", "", 32),
        ToolStatus::Failed => ("✗", "failed", 31),
        ToolStatus::Denied => ("⊘", "denied", 31),
    }
}

fn header(card: &ToolItem, opts: RenderOpts, target: &str) -> String {
    let (glyph, label, code) = status(card.status);
    let mut parts = Vec::new();
    if !label.is_empty() {
        parts.push(label.to_owned());
    }
    if let Some(exit) = card.exit_code {
        parts.push(format!("exit {exit}"));
    }
    if let Some(ms) = card.duration_ms {
        parts.push(format_duration(ms));
    }
    parts.push(format!("{} req", card.requests));
    let target = if target.is_empty() {
        String::new()
    } else {
        format!(" {target}")
    };
    paint(
        &fit(
            &format!("{glyph} {}{target} · {}", card.tool, parts.join(" · ")),
            opts,
            0,
        ),
        code,
        opts.color,
    )
}

fn numbered(lines: &[&str], first: usize, opts: RenderOpts) -> Vec<String> {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let prefix = format!("{:>3}  ", first + index);
            bar(
                &format!(
                    "{}{}",
                    dim(&prefix, opts),
                    terminal_style::highlight_code(&fit(line, opts, prefix.len() + 4), opts.color)
                ),
                opts,
            )
        })
        .collect()
}

fn render_body(body: &Body, opts: RenderOpts) -> Vec<String> {
    match body {
        Body::Source {
            lines,
            remaining,
            hint,
            ..
        } => {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            let mut out = numbered(&lines, 1, opts);
            if *remaining > 0 {
                out.push(bar(
                    &dim(
                        &fit(
                            &format!(
                                "… {} · {hint}",
                                plural(u64::try_from(*remaining).unwrap_or(u64::MAX), "more line")
                            ),
                            opts,
                            4,
                        ),
                        opts,
                    ),
                    opts,
                ));
            }
            out
        }
        Body::Diff { hunk, .. } => diff::format_hunk(hunk)
            .iter()
            .zip(hunk)
            .map(|(text, line)| {
                let code = match line.kind {
                    DiffKind::Context => 0,
                    DiffKind::Remove => 31,
                    DiffKind::Add => 32,
                    DiffKind::Skip => 2,
                };
                bar(&paint(&fit(text, opts, 4), code, opts.color), opts)
            })
            .collect(),
        Body::Output { lines, remaining } => render_list(lines, *remaining, "more line", opts),
        Body::Paths { paths, remaining } => render_list(paths, *remaining, "more file", opts),
    }
}

fn render_list(lines: &[String], remaining: usize, noun: &str, opts: RenderOpts) -> Vec<String> {
    let mut out: Vec<String> = lines
        .iter()
        .map(|line| bar(&fit(line, opts, 4), opts))
        .collect();
    if remaining > 0 {
        out.push(bar(
            &dim(
                &format!(
                    "… {}",
                    plural(u64::try_from(remaining).unwrap_or(u64::MAX), noun)
                ),
                opts,
            ),
            opts,
        ));
    }
    out
}

fn render_decision(decision: &Decision) -> String {
    let mut parts = transcript::decision_head(decision);
    if let Some(head) = parts.first_mut()
        && let Some(unit) = decision.unit.as_ref().filter(|unit| !unit.is_empty())
    {
        *head = format!("{unit} · {head}");
    }
    let alternatives = decision
        .options
        .iter()
        .skip(1)
        .map(|option| format!("{} {}", option.label, transcript::pct(option.probability)))
        .collect::<Vec<_>>()
        .join(", ");
    if !alternatives.is_empty() {
        parts.push(format!("alt {alternatives}"));
    }
    parts.join(" · ")
}

pub fn render_item(item: &Item, opts: RenderOpts) -> Vec<String> {
    match item {
        Item::Prompt(text) => {
            let mut lines = text.split('\n');
            let first = lines.next().unwrap_or_default();
            let mut out = vec![paint(&fit(&format!("› {first}"), opts, 0), 1, opts.color)];
            out.extend(lines.map(|line| fit(&format!("  {line}"), opts, 0)));
            out
        }
        Item::Resume(text) => vec![paint(
            &fit(&format!("⤵ resume · {text}"), opts, 0),
            36,
            opts.color,
        )],
        Item::Tool(card) => {
            let mut out = vec![header(card, opts, &card.target)];
            if let Some(body) = &card.body {
                out.extend(render_body(body, opts));
            }
            out
        }
        Item::Turn { turn, files, plan } => {
            let plan = plan.split('\n').next().unwrap_or_default();
            let suffix = if plan.is_empty() {
                String::new()
            } else {
                format!(" · plan: {plan}")
            };
            vec![dim(
                &fit(
                    &format!("── turn {turn} · {}{suffix}", plural(*files, "file")),
                    opts,
                    0,
                ),
                opts,
            )]
        }
        Item::Update(text) => vec![paint(
            &fit(&format!("↳ update · {text}"), opts, 0),
            36,
            opts.color,
        )],
        Item::Trace(decisions) => {
            let title = if decisions.is_empty() {
                "trace · no decisions".to_owned()
            } else {
                format!(
                    "trace · {}",
                    plural(
                        u64::try_from(decisions.len()).unwrap_or(u64::MAX),
                        "decision"
                    )
                )
            };
            let mut out = vec![fit(&title, opts, 0)];
            out.extend(decisions.iter().map(|decision| {
                format!(
                    "  {}",
                    paint(
                        &fit(&render_decision(decision), opts, 2),
                        if decision.low_confidence { 33 } else { 0 },
                        opts.color
                    )
                )
            }));
            out
        }
        Item::Summary(summary) => render_summary(summary, opts),
        Item::Note { text, tone } => {
            let code = match tone {
                transcript::Tone::Plain => 0,
                transcript::Tone::Info => 36,
                transcript::Tone::Warning => 33,
                transcript::Tone::Error => 31,
            };
            text.split('\n')
                .map(|line| paint(&fit(line, opts, 0), code, opts.color))
                .collect()
        }
    }
}

pub fn render_summary(summary: &Summary, opts: RenderOpts) -> Vec<String> {
    let turns = summary.limits.as_ref().map_or_else(
        || plural(summary.turns, "turn"),
        |limits| format!("{}/{} turns", summary.turns, limits.turns),
    );
    let requests = summary.limits.as_ref().map_or_else(
        || plural(summary.requests, "request"),
        |limits| format!("{}/{} requests", summary.requests, limits.requests),
    );
    let budget = format!(
        "{} · {turns} · {requests} · {} tokens · run {}",
        format_duration(summary.duration_ms),
        summary
            .usage
            .input_tokens
            .saturating_add(summary.usage.output_tokens),
        summary.run_id
    );
    let mut out = vec![paint(
        &format!("[{}]", summary.status.as_str()),
        if summary.status == RunStatus::Completed {
            32
        } else {
            33
        },
        opts.color,
    )];
    out.extend(
        summary
            .facts
            .iter()
            .map(|fact| format!("  {}", fit(fact, opts, 2))),
    );
    if summary.omitted > 0 {
        out.push(format!(
            "  {} in the run log.",
            plural(
                u64::try_from(summary.omitted).unwrap_or(u64::MAX),
                "more outcome"
            )
        ));
    }
    if !summary.reason.is_empty() {
        out.extend(
            summary
                .reason
                .split('\n')
                .map(|line| format!("  {}", fit(line, opts, 2))),
        );
    }
    out.push(dim(&fit(&budget, opts, 0), opts));
    out
}

pub fn render_live(
    live: &Live,
    state: &Transcript,
    opts: RenderOpts,
    max: Option<usize>,
) -> Vec<String> {
    let strip = format!("  {}", fit(&state.strip(), opts, 2));
    if live.card.status == ToolStatus::Awaiting {
        let mut out = render_item(
            &Item::Tool(live.card.clone()),
            RenderOpts {
                width: None,
                ..opts
            },
        );
        out.push(strip);
        return out;
    }
    let max = max.unwrap_or(LIVE_LINES);
    if max == 0 {
        return vec![strip];
    }
    let mut out = vec![header(
        &live.card,
        opts,
        live.path.as_deref().unwrap_or(&live.card.target),
    )];
    if live.card.status == ToolStatus::Running {
        let all: Vec<&str> = if live.output.is_empty() {
            Vec::new()
        } else {
            live.output
                .strip_suffix('\n')
                .unwrap_or(&live.output)
                .split('\n')
                .collect()
        };
        out.extend(
            all.iter()
                .skip(all.len().saturating_sub(max.min(OUTPUT_LINES)))
                .map(|line| bar(&fit(line, opts, 4), opts)),
        );
    } else {
        let source = live.source.as_deref().unwrap_or_default();
        let all: Vec<&str> = source
            .strip_suffix('\n')
            .unwrap_or(source)
            .split('\n')
            .collect();
        let start = all.len().saturating_sub(max);
        out.extend(numbered(&all[start..], start + 1, opts));
        if let Some(search) = live.search.as_ref().filter(|text| !text.is_empty()) {
            out.push(format!("  {}", fit(&format!("search · {search}"), opts, 2)));
        }
    }
    out.push(strip);
    out
}

pub fn render_step(live: &Live, search: bool) -> String {
    if search {
        return format!("  search · {}", live.search.as_deref().unwrap_or_default());
    }
    let unit = live
        .unit
        .as_ref()
        .filter(|text| !text.is_empty())
        .map_or_else(String::new, |unit| format!("{unit} · "));
    format!(
        "  {unit}{} → {}",
        live.slot.as_deref().unwrap_or_default(),
        live.production.as_deref().unwrap_or_default()
    )
}
