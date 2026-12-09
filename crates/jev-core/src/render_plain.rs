use crate::diff::{self, DiffKind};
use crate::terminal_style::{self, display_text, paint};
use crate::timing::format_duration;
use crate::transcript::{self, Body, Decision, Item, Live, Summary, ToolItem, ToolStatus};
use crate::types::RunStatus;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderOpts {
    pub color: bool,
}

fn plural(n: u64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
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
        &display_text(&format!(
            "{glyph} {}{target} · {}",
            card.tool,
            parts.join(" · ")
        )),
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
                    terminal_style::highlight_code(&display_text(line), opts.color)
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
                        &display_text(&format!(
                            "… {} · {hint}",
                            plural(u64::try_from(*remaining).unwrap_or(u64::MAX), "more line")
                        )),
                        opts,
                    ),
                    opts,
                ));
            }
            out
        }
        Body::Diff { hunk } => diff::format_hunk(hunk)
            .iter()
            .zip(hunk)
            .map(|(text, line)| {
                let code = match line.kind {
                    DiffKind::Context => 0,
                    DiffKind::Remove => 31,
                    DiffKind::Add => 32,
                    DiffKind::Skip => 2,
                };
                bar(&paint(&display_text(text), code, opts.color), opts)
            })
            .collect(),
        Body::Output { lines, remaining } => render_list(lines, *remaining, "more line", opts),
        Body::Paths { paths, remaining } => render_list(paths, *remaining, "more file", opts),
    }
}

fn render_list(lines: &[String], remaining: usize, noun: &str, opts: RenderOpts) -> Vec<String> {
    let mut out: Vec<String> = lines
        .iter()
        .map(|line| bar(&display_text(line), opts))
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
            let mut out = vec![paint(&display_text(&format!("› {first}")), 1, opts.color)];
            out.extend(lines.map(|line| display_text(&format!("  {line}"))));
            out
        }
        Item::Resume(text) => vec![paint(
            &display_text(&format!("⤵ resume · {text}")),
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
                &display_text(&format!(
                    "── turn {turn} · {}{suffix}",
                    plural(*files, "file")
                )),
                opts,
            )]
        }
        Item::Update(text) => vec![paint(
            &display_text(&format!("↳ update · {text}")),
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
            let mut out = vec![display_text(&title)];
            out.extend(decisions.iter().map(|decision| {
                format!(
                    "  {}",
                    paint(
                        &display_text(&render_decision(decision)),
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
                .map(|line| paint(&display_text(line), code, opts.color))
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
            .map(|fact| format!("  {}", display_text(fact))),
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
                .map(|line| format!("  {}", display_text(line))),
        );
    }
    out.push(dim(&display_text(&budget), opts));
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

#[cfg(test)]
mod tests {
    use super::{RenderOpts, render_item};
    use crate::transcript::{Body, Item, ToolItem, ToolStatus};

    const OFF: RenderOpts = RenderOpts { color: false };

    fn tool() -> ToolItem {
        ToolItem {
            status: ToolStatus::Done,
            tool: "bash".to_owned(),
            target: "cat hello.txt".to_owned(),
            body: None,
            started_ms: 0,
            duration_ms: Some(8),
            requests: 2,
            exit_code: Some(0),
            host: false,
        }
    }

    #[test]
    fn bash_cards_show_exit_duration_output_and_failed_denied_or_awaiting_status() {
        let mut card = tool();
        card.body = Some(Body::Output {
            lines: vec!["hello".to_owned(), "world".to_owned()],
            remaining: 3,
        });
        assert_eq!(
            render_item(&Item::Tool(card.clone()), OFF),
            [
                "✓ bash cat hello.txt · exit 0 · 8 ms · 2 req",
                "  │ hello",
                "  │ world",
                "  │ … 3 more lines"
            ]
        );
        card.status = ToolStatus::Failed;
        card.target = "cat missing".to_owned();
        card.exit_code = Some(1);
        card.body = Some(Body::Output {
            lines: vec!["cat: missing: No such file".to_owned()],
            remaining: 0,
        });
        assert_eq!(
            render_item(&Item::Tool(card.clone()), OFF),
            [
                "✗ bash cat missing · failed · exit 1 · 8 ms · 2 req",
                "  │ cat: missing: No such file"
            ]
        );
        card.status = ToolStatus::Denied;
        card.target = "rm -rf build".to_owned();
        card.exit_code = None;
        card.duration_ms = Some(0);
        card.requests = 0;
        card.body = Some(Body::Output {
            lines: vec!["\u{1b}[31mred\u{1b}[0m\tx".to_owned()],
            remaining: 0,
        });
        assert_eq!(
            render_item(&Item::Tool(card), OFF),
            [
                "⊘ bash rm -rf build · denied · 0 ms · 0 req",
                "  │ red    x"
            ]
        );
    }

    #[test]
    fn awaiting_cards_render_full_width_without_clipping() {
        let first = format!("echo {}", "a".repeat(100));
        let mut card = tool();
        card.target = format!("{first} …");
        card.status = ToolStatus::Awaiting;
        card.duration_ms = None;
        card.exit_code = None;
        card.requests = 0;
        card.body = Some(Body::Output {
            lines: vec![first.clone(), "touch x".to_owned()],
            remaining: 0,
        });
        let pane = render_item(&Item::Tool(card), OFF);
        assert_eq!(
            pane[0],
            format!("? bash {first} … · needs approval · 0 req")
        );
        assert_eq!(pane[1], format!("  │ {first}"));
        assert_eq!(pane[2], "  │ touch x");
    }
}
