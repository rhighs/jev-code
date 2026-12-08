use jev_core::diff::{DiffKind, DiffLine};
use jev_core::render_plain::{self, RenderOpts};
use jev_core::transcript::{Body, Decision, Item, Live, Summary, ToolItem, ToolStatus, Transcript};
use jev_core::types::{DecisionOption, Limits, RunStatus, Usage};

const OFF: RenderOpts = RenderOpts {
    color: false,
    width: None,
};

fn tool() -> ToolItem {
    ToolItem {
        turn: 1,
        status: ToolStatus::Done,
        tool: "write_file".to_owned(),
        target: "hello.py".to_owned(),
        body: None,
        started_ms: 0,
        duration_ms: Some(12),
        requests: 1,
        exit_code: None,
        host: false,
    }
}

fn summary() -> Summary {
    Summary {
        run_id: "r1".to_owned(),
        status: RunStatus::Completed,
        reason: String::new(),
        facts: vec![
            "Wrote hello.py.".to_owned(),
            "Bash exited with code 0.".to_owned(),
        ],
        omitted: 0,
        turns: 2,
        requests: 4,
        limits: Some(Limits {
            turns: 50,
            requests: 512,
        }),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 2,
        },
        duration_ms: 500,
    }
}

fn live(card: ToolItem) -> Live {
    Live {
        card,
        path: None,
        field: None,
        source: None,
        slot: None,
        production: None,
        unit: None,
        candidate: None,
        decision: None,
        latest: Default::default(),
        output: String::new(),
        search: None,
        grid: None,
    }
}

fn decision(
    choice: &str,
    options: &[(&str, f64)],
    slot: Option<&str>,
    unit: Option<&str>,
    low: bool,
) -> Decision {
    Decision {
        turn: 1,
        choice: choice.to_owned(),
        confidence: None,
        options: options
            .iter()
            .map(|(label, probability)| DecisionOption {
                label: (*label).to_owned(),
                probability: *probability,
            })
            .collect(),
        low_confidence: low,
        field: slot.map(|_| "content".to_owned()),
        slot: slot.map(str::to_owned),
        unit: unit.map(str::to_owned),
        candidate: None,
        decision_id: None,
        wave: None,
    }
}

#[test]
fn prompt_turn_update_and_resume_rows_match_plain_output() {
    assert_eq!(
        render_plain::render_item(&Item::Prompt("Write hello.py\nwith tests".to_owned()), OFF),
        ["› Write hello.py", "  with tests"]
    );
    assert_eq!(
        render_plain::render_item(
            &Item::Turn {
                turn: 1,
                files: 0,
                plan: String::new()
            },
            OFF
        ),
        ["── turn 1 · 0 files"]
    );
    assert_eq!(
        render_plain::render_item(
            &Item::Turn {
                turn: 2,
                files: 1,
                plan: "Write tests\nthen run".to_owned()
            },
            OFF
        ),
        ["── turn 2 · 1 file · plan: Write tests"]
    );
    assert_eq!(
        render_plain::render_item(&Item::Update("Also add tests.".to_owned()), OFF),
        ["↳ update · Also add tests."]
    );
    assert_eq!(
        render_plain::render_item(&Item::Resume("old run".to_owned()), OFF),
        ["⤵ resume · old run"]
    );
}

#[test]
fn source_is_numbered_clipped_and_optionally_colored() {
    let mut card = tool();
    card.body = Some(Body::Source {
        path: "hello.py".to_owned(),
        lines: (1..=8).map(|line| format!("line {line}")).collect(),
        remaining: 6,
        hint: "/show hello.py".to_owned(),
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card.clone()), OFF),
        [
            "✓ write_file hello.py · 12 ms · 1 req",
            "  │   1  line 1",
            "  │   2  line 2",
            "  │   3  line 3",
            "  │   4  line 4",
            "  │   5  line 5",
            "  │   6  line 6",
            "  │   7  line 7",
            "  │   8  line 8",
            "  │ … 6 more lines · /show hello.py"
        ]
    );
    card.body = Some(Body::Source {
        path: "a.py".to_owned(),
        lines: vec!["x = 1".to_owned()],
        remaining: 0,
        hint: "/show a.py".to_owned(),
    });
    let colored = render_plain::render_item(
        &Item::Tool(card),
        RenderOpts {
            color: true,
            width: None,
        },
    );
    assert!(colored[0].starts_with("\u{1b}[32m"));
    assert!(colored[1].contains("\u{1b}[35m1\u{1b}[0m"));
}

#[test]
fn edit_hunks_mark_context_removals_additions_and_skips() {
    let mut card = tool();
    card.tool = "edit_file".to_owned();
    card.target = "main.py".to_owned();
    card.duration_ms = Some(3);
    card.requests = 0;
    card.body = Some(Body::Diff {
        path: "main.py".to_owned(),
        hunk: [
            (DiffKind::Context, "x = 1"),
            (DiffKind::Remove, "print('Correct', None)"),
            (DiffKind::Add, "print('Correct')"),
            (DiffKind::Skip, "3 unchanged lines"),
        ]
        .into_iter()
        .map(|(kind, text)| DiffLine {
            kind,
            text: text.to_owned(),
        })
        .collect(),
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card), OFF),
        [
            "✓ edit_file main.py · 3 ms · 0 req",
            "  │  x = 1",
            "  │ -print('Correct', None)",
            "  │ +print('Correct')",
            "  │ …3 unchanged lines"
        ]
    );
}

#[test]
fn bash_cards_show_exit_duration_output_and_failed_denied_or_awaiting_status() {
    let mut card = tool();
    card.tool = "bash".to_owned();
    card.target = "cat hello.txt".to_owned();
    card.exit_code = Some(0);
    card.duration_ms = Some(8);
    card.requests = 2;
    card.body = Some(Body::Output {
        lines: vec!["hello".to_owned(), "world".to_owned()],
        remaining: 3,
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card.clone()), OFF),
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
        render_plain::render_item(&Item::Tool(card.clone()), OFF),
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
        lines: vec!["Host declined this tool call.".to_owned()],
        remaining: 0,
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card.clone()), OFF),
        [
            "⊘ bash rm -rf build · denied · 0 ms · 0 req",
            "  │ Host declined this tool call."
        ]
    );
    card.status = ToolStatus::Awaiting;
    card.duration_ms = None;
    card.body = None;
    assert_eq!(
        render_plain::render_item(&Item::Tool(card.clone()), OFF),
        ["? bash rm -rf build · needs approval · 0 req"]
    );
    card.body = Some(Body::Output {
        lines: vec!["\u{1b}[31mred\u{1b}[0m\tx".to_owned()],
        remaining: 0,
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card), OFF)[1],
        "  │ red    x"
    );
}

#[test]
fn multi_file_cards_list_paths_and_remaining_count() {
    let mut card = tool();
    card.tool = "write_files".to_owned();
    card.target = "3 files".to_owned();
    card.body = Some(Body::Paths {
        paths: vec!["main.py".to_owned(), "pkg/__init__.py".to_owned()],
        remaining: 1,
    });
    assert_eq!(
        render_plain::render_item(&Item::Tool(card), OFF),
        [
            "✓ write_files 3 files · 12 ms · 1 req",
            "  │ main.py",
            "  │ pkg/__init__.py",
            "  │ … 1 more file"
        ]
    );
}

#[test]
fn trace_lists_probabilities_alternatives_and_unit_names() {
    let decisions = vec![
        decision(
            "Expr",
            &[("Expr", 0.41), ("Assign", 0.39), ("Return", 0.2)],
            Some("stmt"),
            None,
            true,
        ),
        decision("write_file", &[("write_file", 1.0)], None, None, false),
        decision("return", &[], Some("function_body"), Some("greet"), false),
    ];
    assert_eq!(
        render_plain::render_item(&Item::Trace(decisions), OFF),
        [
            "trace · 3 decisions",
            "  stmt → Expr · 41% · low confidence · alt Assign 39%, Return 20%",
            "  action → write_file · 100%",
            "  greet · function_body → return"
        ]
    );
    assert_eq!(
        render_plain::render_item(&Item::Trace(Vec::new()), OFF),
        ["trace · no decisions"]
    );
}

#[test]
fn summaries_have_a_fixed_shape_with_limits_and_omitted_outcomes() {
    let mut summary = summary();
    assert_eq!(
        render_plain::render_summary(&summary, OFF),
        [
            "[completed]",
            "  Wrote hello.py.",
            "  Bash exited with code 0.",
            "500 ms · 2/50 turns · 4/512 requests · 12 tokens · run r1"
        ]
    );
    assert_eq!(
        render_plain::render_item(&Item::Summary(Box::new(summary.clone())), OFF),
        render_plain::render_summary(&summary, OFF)
    );
    summary.omitted = 3;
    summary.reason = "Because.".to_owned();
    assert_eq!(
        render_plain::render_summary(&summary, OFF),
        [
            "[completed]",
            "  Wrote hello.py.",
            "  Bash exited with code 0.",
            "  3 more outcomes in the run log.",
            "  Because.",
            "500 ms · 2/50 turns · 4/512 requests · 12 tokens · run r1"
        ]
    );
    summary.status = RunStatus::Error;
    summary.facts.clear();
    summary.omitted = 0;
    summary.reason = "Boom.".to_owned();
    summary.turns = 1;
    summary.requests = 1;
    summary.duration_ms = 20;
    summary.limits = None;
    assert_eq!(
        render_plain::render_summary(&summary, OFF),
        [
            "[error]",
            "  Boom.",
            "20 ms · 1 turn · 1 request · 12 tokens · run r1"
        ]
    );
}

#[test]
fn live_area_shows_numbered_source_and_the_paired_decision_strip() {
    let mut card = tool();
    card.status = ToolStatus::Generating;
    card.duration_ms = None;
    let mut live = live(card);
    live.path = Some("hello.py".to_owned());
    live.source = Some("def greet(name):\n    __jev_pending__\n".to_owned());
    live.slot = Some("function_body".to_owned());
    live.production = Some("return".to_owned());
    live.unit = Some("greet".to_owned());
    live.decision = Some(decision(
        "return",
        &[("return", 0.8), ("expr", 0.2)],
        Some("function_body"),
        Some("greet"),
        false,
    ));
    let state = Transcript {
        live: Some(live.clone()),
        requests: 1,
        ..Transcript::default()
    };
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, None),
        [
            "◔ write_file hello.py · generating · 1 req",
            "  │   1  def greet(name):",
            "  │   2      __jev_pending__",
            "  function_body → return · 80% · 1 req"
        ]
    );
    assert_eq!(
        render_plain::render_step(&live, false),
        "  greet · function_body → return"
    );
    live.search = Some("greet · candidate 2 · kept".to_owned());
    assert_eq!(
        render_plain::render_step(&live, true),
        "  search · greet · candidate 2 · kept"
    );
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, Some(1))[1],
        "  │   2      __jev_pending__"
    );
    assert!(
        render_plain::render_live(&live, &state, OFF, None)
            .contains(&"  search · greet · candidate 2 · kept".to_owned())
    );
}

#[test]
fn running_commands_show_the_last_six_lines_and_zero_height_keeps_only_the_strip() {
    let mut card = tool();
    card.tool = "bash".to_owned();
    card.target = "python3 -m http.server".to_owned();
    card.status = ToolStatus::Running;
    card.duration_ms = None;
    card.requests = 0;
    let mut live = live(card);
    live.output = (1..=8).map(|line| format!("line {line}\n")).collect();
    let state = Transcript {
        live: Some(live.clone()),
        ..Transcript::default()
    };
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, None),
        [
            "◐ bash python3 -m http.server · running · 0 req",
            "  │ line 3",
            "  │ line 4",
            "  │ line 5",
            "  │ line 6",
            "  │ line 7",
            "  │ line 8",
            "  choosing…"
        ]
    );
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, Some(0)),
        ["  choosing…"]
    );
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, Some(1)),
        [
            "◐ bash python3 -m http.server · running · 0 req",
            "  │ line 8",
            "  choosing…"
        ]
    );
}

#[test]
fn awaiting_cards_remain_full_width_even_with_zero_height() {
    let first = format!("echo {}", "a".repeat(100));
    let mut card = tool();
    card.tool = "bash".to_owned();
    card.target = format!("{first} …");
    card.status = ToolStatus::Awaiting;
    card.duration_ms = None;
    card.requests = 0;
    card.body = Some(Body::Output {
        lines: vec![first.clone(), "touch x".to_owned()],
        remaining: 0,
    });
    let live = live(card);
    let state = Transcript {
        live: Some(live.clone()),
        ..Transcript::default()
    };
    let pane = render_plain::render_live(
        &live,
        &state,
        RenderOpts {
            width: Some(40),
            ..OFF
        },
        Some(0),
    );
    assert_eq!(
        pane[0],
        format!("? bash {first} … · needs approval · 0 req")
    );
    assert_eq!(pane[1], format!("  │ {first}"));
    assert_eq!(pane[2], "  │ touch x");
}

#[test]
fn fixed_width_escapes_controls_and_clips_without_emitting_terminal_codes() {
    let rows = render_plain::render_item(
        &Item::Prompt("\u{1b}[31mred\u{1b}[0m\tlong text\u{7}".to_owned()),
        RenderOpts {
            width: Some(12),
            ..OFF
        },
    );
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].contains('\u{1b}'));
    assert!(!rows[0].contains('\u{7}'));
    assert!(rows[0].ends_with('…'));
}

#[test]
fn a_pending_live_card_keeps_the_empty_numbered_source_row() {
    let mut card = tool();
    card.status = ToolStatus::Pending;
    card.duration_ms = None;
    card.requests = 0;
    let live = live(card);
    let state = Transcript {
        live: Some(live.clone()),
        ..Transcript::default()
    };
    assert_eq!(
        render_plain::render_live(&live, &state, OFF, None),
        [
            "○ write_file hello.py · pending · 0 req",
            "  │   1  ",
            "  choosing…"
        ]
    );
}
