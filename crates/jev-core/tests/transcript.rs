use jev_core::transcript::{
    self, Body, Item, Live, SessionEvent, ToolItem, ToolStatus, Transcript,
};
use jev_core::types::{HarnessEvent, ToolRecord};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn event(kind: &str, data: Value, turn: u64, at: u64) -> serde_json::Result<HarnessEvent> {
    serde_json::from_value(
        json!({ "type": kind, "data": data, "runId": "r", "timestamp": "t", "elapsedMs": at, "turn": turn }),
    )
}

fn apply(state: &mut Transcript, kind: &str, data: Value) -> serde_json::Result<()> {
    state.apply(&event(kind, data, 1, state.elapsed_ms + 10)?);
    Ok(())
}

fn start() -> serde_json::Result<Transcript> {
    let mut state = Transcript::new();
    state.apply(&event("start", json!({ "schema": 1, "prompt": "Write hello.py", "workspace": "/ws", "decoder": "dynamic", "limits": { "turns": 50, "requests": 512 }, "journal": null }), 0, 0)?);
    Ok(state)
}

fn record(tool: &str, args: Value, ok: bool, output: &str, data: Value) -> Value {
    json!({ "turn": 1, "tool": tool, "args": args, "result": { "ok": ok, "output": output, "data": data } })
}

fn end(state: &mut Transcript, status: &str, summary: &str) -> serde_json::Result<()> {
    apply(
        state,
        "end",
        json!({ "status": status, "summary": summary, "modelSummary": null, "turns": 1, "requests": 4, "usage": { "inputTokens": 10, "outputTokens": 2 }, "startedAt": "a", "endedAt": "b", "durationMs": 500 }),
    )
}

fn text(
    state: &mut Transcript,
    field: &str,
    value: &str,
    ast: Option<Value>,
) -> serde_json::Result<()> {
    let mut data = json!({ "field": field, "bytes": value.len(), "done": false, "change": { "replace": value }, "decoder": if ast.is_some() { "ast" } else { "choice" }, "step": 1, "cursor": { "row": 0, "column": 0, "offset": 0 } });
    if let Some(ast) = ast {
        data["ast"] = ast;
    }
    apply(state, "text", data)
}

fn tools(state: &Transcript) -> Vec<&ToolItem> {
    state
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect()
}

fn live(state: &Transcript) -> &Live {
    match &state.live {
        Some(live) => live,
        None => unreachable!("expected a live card"),
    }
}

#[test]
fn happy_path_clips_source_tracks_files_and_finishes_with_a_summary() -> TestResult {
    let mut state = start()?;
    let content = (1..=14)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    apply(&mut state, "turn", json!({ "files": 0, "plan": "" }))?;
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "write_file", "confidence": 1, "options": [{ "label": "write_file", "probability": 1 }] }),
    )?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "free", "confidence": 1, "field": "content", "phase": "plan" }),
    )?;
    text(&mut state, "path", "hello.py", None)?;
    text(&mut state, "content", &content, None)?;
    let args = json!({ "path": "hello.py", "content": content });
    apply(
        &mut state,
        "tool_start",
        json!({ "tool": "write_file", "args": args }),
    )?;
    apply(
        &mut state,
        "tool_end",
        record(
            "write_file",
            args,
            true,
            "Wrote 100 bytes to hello.py.",
            json!({ "path": "/ws/hello.py", "bytes": 100 }),
        ),
    )?;
    apply(
        &mut state,
        "turn_end",
        json!({ "durationMs": 80, "elapsedMs": 90, "requests": 2 }),
    )?;
    end(&mut state, "completed", "Wrote hello.py.")?;
    assert_eq!(state.schema, Some(1));
    assert!(matches!(
        state.items.as_slice(),
        [
            Item::Prompt(_),
            Item::Turn { .. },
            Item::Tool(_),
            Item::Summary(_)
        ]
    ));
    let cards = tools(&state);
    assert_eq!(cards.len(), 1);
    let card = cards[0];
    assert_eq!(card.status, ToolStatus::Done);
    assert_eq!(card.tool, "write_file");
    assert_eq!(card.target, "hello.py");
    assert_eq!(card.requests, 1);
    assert!(card.duration_ms.is_some());
    let Some(Body::Source {
        lines,
        remaining,
        hint,
        ..
    }) = &card.body
    else {
        panic!("expected source")
    };
    assert_eq!(lines.len(), 8);
    assert_eq!(lines[0], "line 1");
    assert_eq!(*remaining, 6);
    assert_eq!(hint, "/show hello.py");
    assert_eq!(state.files, ["hello.py"]);
    assert!(state.live.is_none());
    assert_eq!(state.requests, 2);
    let Some(Item::Summary(summary)) = state.items.last() else {
        panic!("expected summary")
    };
    assert_eq!(summary.status.as_str(), "completed");
    assert_eq!(summary.facts, ["Wrote hello.py."]);
    assert_eq!(summary.reason, "");
    assert_eq!(summary.requests, 4);
    assert_eq!(
        summary
            .limits
            .as_ref()
            .map(|limits| (limits.turns, limits.requests)),
        Some((50, 512))
    );
    Ok(())
}

#[test]
fn edits_hold_a_marked_hunk_and_track_the_written_path() -> TestResult {
    let mut state = start()?;
    let args = json!({ "path": "main.py", "old_text": "print('Correct', None)", "new_text": "print('Correct')" });
    apply(&mut state, "action", json!({ "tool": "edit_file" }))?;
    apply(
        &mut state,
        "tool_start",
        json!({ "tool": "edit_file", "args": args }),
    )?;
    apply(
        &mut state,
        "tool_end",
        record("edit_file", args, true, "Edited main.py.", Value::Null),
    )?;
    let cards = tools(&state);
    let Some(Body::Diff { hunk, .. }) = &cards[0].body else {
        panic!("expected diff")
    };
    assert_eq!(
        jev_core::diff::format_hunk(hunk),
        ["-print('Correct', None)", "+print('Correct')"]
    );
    assert_eq!(state.files, ["main.py"]);
    Ok(())
}

#[test]
fn close_options_or_low_confidence_mark_a_decision_and_preserve_its_options() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    text(
        &mut state,
        "content",
        "def __jev_pending__",
        Some(json!({ "slot": "module_body", "production": "FunctionDef", "symbols": [] })),
    )?;
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "Expr", "confidence": 0.9, "field": "content", "slot": "stmt", "options": [{ "label": "Expr", "probability": 0.41 }, { "label": "Assign", "probability": 0.39 }, { "label": "Return", "probability": 0.2 }] }),
    )?;
    let decision = live(&state).decision.as_ref().ok_or("expected decision")?;
    assert_eq!(decision.choice, "Expr");
    assert!(decision.low_confidence);
    assert_eq!(state.decisions.len(), 1);
    assert_eq!(
        state.decisions[0]
            .options
            .iter()
            .map(|option| (option.label.as_str(), option.probability))
            .collect::<Vec<_>>(),
        [("Expr", 0.41), ("Assign", 0.39), ("Return", 0.2)]
    );
    assert!(state.strip().contains("stmt → Expr · 41% · low confidence"));
    for (confidence, low) in [(0.95, false), (0.4, true)] {
        apply(
            &mut state,
            "decision",
            json!({ "model": "m", "choice": "Name", "confidence": confidence, "field": "content", "slot": "expr", "options": [{ "label": "Name", "probability": 0.7 }, { "label": "Call", "probability": 0.3 }] }),
        )?;
        assert_eq!(
            live(&state)
                .decision
                .as_ref()
                .map(|decision| decision.low_confidence),
            Some(low)
        );
    }
    Ok(())
}

#[test]
fn ring_and_trace_keep_only_the_requested_tail() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    for index in 0..25 {
        apply(
            &mut state,
            "decision",
            json!({ "model": "m", "choice": format!("c{index}"), "confidence": 1 }),
        )?;
    }
    assert_eq!(state.decisions.len(), 20);
    assert_eq!(state.decisions[0].choice, "c5");
    assert_eq!(state.decisions[19].choice, "c24");
    assert_eq!(state.requests, 25);
    state.trace(2);
    let Some(Item::Trace(trace)) = state.items.last() else {
        panic!("expected trace")
    };
    assert_eq!(
        trace
            .iter()
            .map(|decision| decision.choice.as_str())
            .collect::<Vec<_>>(),
        ["c23", "c24"]
    );
    state.trace(100);
    assert!(matches!(state.items.last(), Some(Item::Trace(trace)) if trace.len() == 20));
    Ok(())
}

#[test]
fn multi_file_cards_list_and_track_every_path() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_files" }))?;
    assert_eq!(live(&state).card.target, "");
    let paths = ["main.py", "pkg/__init__.py", "pkg/mod.py"];
    apply(
        &mut state,
        "tool_end",
        record(
            "write_files",
            json!({ "files": "{}" }),
            true,
            "Wrote 3 files.",
            json!({ "paths": paths, "bytes": 30 }),
        ),
    )?;
    let cards = tools(&state);
    assert_eq!(cards[0].target, "3 files");
    assert_eq!(
        cards[0].body,
        Some(Body::Paths {
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            remaining: 0
        })
    );
    assert_eq!(state.files, paths);
    Ok(())
}

#[test]
fn bash_accumulates_output_and_clips_six_lines_with_exit_code() -> TestResult {
    let mut state = start()?;
    let output = (0..9)
        .map(|index| format!("out {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let args = json!({ "command": "ls", "cwd": ".", "timeout_ms": 1000 });
    apply(&mut state, "action", json!({ "tool": "bash" }))?;
    apply(
        &mut state,
        "tool_start",
        json!({ "tool": "bash", "args": args }),
    )?;
    for chunk in [&output[..20], &output[20..]] {
        apply(
            &mut state,
            "tool_output",
            json!({ "stream": "stdout", "text": chunk }),
        )?;
    }
    apply(
        &mut state,
        "tool_end",
        record(
            "bash",
            args,
            false,
            "fallback output",
            json!({ "exitCode": 2 }),
        ),
    )?;
    let cards = tools(&state);
    assert_eq!(cards[0].status, ToolStatus::Failed);
    assert_eq!(cards[0].target, "ls");
    assert_eq!(cards[0].exit_code, Some(2));
    assert_eq!(
        cards[0].body,
        Some(Body::Output {
            lines: (0..6).map(|index| format!("out {index}")).collect(),
            remaining: 3
        })
    );
    Ok(())
}

#[test]
fn noncompleted_runs_and_rejected_completion_have_factual_summaries() -> TestResult {
    for (status, reason) in [
        ("limited", "Request budget exhausted (512)."),
        ("cancelled", "Cancelled by the operator."),
        ("error", "Jev returned invalid usage metadata."),
    ] {
        let mut state = start()?;
        end(&mut state, status, reason)?;
        let Some(Item::Summary(summary)) = state.items.last() else {
            panic!("expected summary")
        };
        assert_eq!(summary.status.as_str(), status);
        assert_eq!(summary.reason, reason);
        assert!(summary.facts.is_empty());
    }
    let mut state = start()?;
    apply(
        &mut state,
        "tool_end",
        record(
            "write_file",
            json!({ "path": "a.txt", "content": "x" }),
            true,
            "Wrote 1 bytes to a.txt.",
            Value::Null,
        ),
    )?;
    end(
        &mut state,
        "limited",
        "Wrote a.txt.\nStopped after 3 rejected completion checks without an implementation change.",
    )?;
    let Some(Item::Summary(summary)) = state.items.last() else {
        panic!("expected summary")
    };
    assert_eq!(summary.facts, ["Wrote a.txt."]);
    assert!(summary.reason.starts_with("Stopped after 3 rejected"));
    Ok(())
}

#[test]
fn rejected_finish_is_a_failed_card_and_end_clears_the_live_area() -> TestResult {
    let mut state = start()?;
    let rejection = "Completion rejected (1/3): the completion check selected continue.";
    apply(&mut state, "action", json!({ "tool": "finish" }))?;
    apply(
        &mut state,
        "tool_end",
        record("finish", json!({}), false, rejection, Value::Null),
    )?;
    apply(&mut state, "action", json!({ "tool": "finish" }))?;
    end(
        &mut state,
        "completed",
        "Jev reported completion; no external tool actions were performed.",
    )?;
    let cards = tools(&state);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].status, ToolStatus::Failed);
    assert_eq!(
        cards[0].body,
        Some(Body::Output {
            lines: vec![rejection.to_owned()],
            remaining: 0
        })
    );
    assert!(state.live.is_none());
    assert!(matches!(state.items.last(), Some(Item::Summary(_))));
    Ok(())
}

#[test]
fn permission_can_be_denied_allowed_or_interrupted_without_running_a_tool() -> TestResult {
    let args = json!({ "command": "rm -rf build", "cwd": ".", "timeout_ms": 1000 });
    let mut awaiting = start()?;
    apply(&mut awaiting, "action", json!({ "tool": "bash" }))?;
    awaiting.apply_session(&SessionEvent::Permission {
        tool: "bash".to_owned(),
        args: serde_json::from_value(args.clone())?,
    });
    assert_eq!(live(&awaiting).card.status, ToolStatus::Awaiting);
    assert_eq!(live(&awaiting).card.target, "rm -rf build");
    for (allowed, ok, output, status) in [
        (
            Some(false),
            false,
            "Host declined this tool call. Choose another action or explain the blocker.",
            ToolStatus::Denied,
        ),
        (Some(true), true, "ok", ToolStatus::Done),
        (
            None,
            false,
            "New user instructions arrived before execution. Reconsider this action using the updated task.",
            ToolStatus::Failed,
        ),
    ] {
        let mut state = awaiting.clone();
        if let Some(allowed) = allowed {
            state.apply_session(&SessionEvent::PermissionResult {
                tool: "bash".to_owned(),
                allowed,
            });
            assert_eq!(
                live(&state).card.status,
                if allowed {
                    ToolStatus::Running
                } else {
                    ToolStatus::Denied
                }
            );
        }
        if ok {
            apply(
                &mut state,
                "tool_start",
                json!({ "tool": "bash", "args": args }),
            )?;
        }
        apply(
            &mut state,
            "tool_end",
            record("bash", args.clone(), ok, output, Value::Null),
        )?;
        assert_eq!(tools(&state)[0].status, status);
    }
    Ok(())
}

#[test]
fn interleaved_unit_decisions_pair_by_identity_and_batches_only_count_requests() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    assert_eq!(state.strip(), "choosing…");
    for (unit, choice) in [("area", "Return"), ("main", "Expr")] {
        apply(
            &mut state,
            "decision",
            json!({ "model": "m", "choice": choice, "confidence": 1, "field": "content", "slot": "stmt", "unit": unit }),
        )?;
        assert_eq!(
            live(&state)
                .decision
                .as_ref()
                .and_then(|decision| decision.unit.as_deref()),
            Some("area")
        );
        text(
            &mut state,
            "content",
            "source",
            Some(json!({ "slot": "stmt", "production": choice, "unit": unit, "symbols": [] })),
        )?;
        assert_eq!(
            live(&state)
                .decision
                .as_ref()
                .and_then(|decision| decision.unit.as_deref()),
            Some(unit)
        );
    }
    let decision = live(&state).decision.clone();
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "questions": 6 }),
    )?;
    assert_eq!(live(&state).decision, decision);
    assert_eq!(state.requests, 3);
    assert_eq!(state.decisions.len(), 2);
    text(
        &mut state,
        "content",
        "source",
        Some(json!({ "slot": "name", "production": "x", "unit": "main", "symbols": [] })),
    )?;
    let decision = live(&state).decision.as_ref().ok_or("expected decision")?;
    assert_eq!(decision.choice, "x");
    assert_eq!(decision.confidence, None);
    assert!(!decision.low_confidence);
    assert!(state.strip().starts_with("name → x · "));
    Ok(())
}

#[test]
fn wave_questions_count_once_and_pair_steps_by_decision_id() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    for (slot, choice, id) in [("argument_0", "number", 11), ("argument_1", "string", 12)] {
        apply(
            &mut state,
            "decision",
            json!({ "model": "m", "choice": choice, "confidence": 1, "field": "content", "slot": slot, "decisionId": id, "wave": 7, "options": [{ "label": choice, "probability": 0.8 }, { "label": "other", "probability": 0.2 }] }),
        )?;
        assert_eq!(state.requests, 1);
        assert_eq!(live(&state).card.requests, 1);
        assert_eq!(
            live(&state)
                .decision
                .as_ref()
                .and_then(|decision| decision.decision_id),
            Some(11)
        );
    }
    assert_eq!(state.decisions.len(), 2);
    for (slot, choice, id) in [("argument_0", "number", 11), ("argument_1", "string", 12)] {
        text(
            &mut state,
            "content",
            "source",
            Some(json!({ "slot": slot, "production": choice, "decisionId": id, "symbols": [] })),
        )?;
        let decision = live(&state).decision.as_ref().ok_or("expected decision")?;
        assert_eq!(decision.decision_id, Some(id));
        assert_eq!(decision.wave, Some(7));
        assert_eq!(decision.choice, choice);
    }
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "Add", "field": "content", "slot": "operator", "decisionId": 13, "wave": 8 }),
    )?;
    assert_eq!(state.requests, 2);
    assert_eq!(state.waves.len(), 2);
    assert!(state.strip().ends_with("2 req"));
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "Return", "field": "content", "slot": "stmt", "unit": "area", "decisionId": 21 }),
    )?;
    text(
        &mut state,
        "content",
        "source",
        Some(
            json!({ "slot": "stmt", "production": "Return", "unit": "area", "decisionId": 21, "symbols": [] }),
        ),
    )?;
    assert_eq!(
        live(&state)
            .decision
            .as_ref()
            .and_then(|decision| decision.decision_id),
        Some(21)
    );
    Ok(())
}

#[test]
fn text_updates_path_source_and_phase_then_end_clears_live() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    assert_eq!(transcript::live_phase(live(&state)), "deciding");
    text(&mut state, "path", "app.py", None)?;
    text(
        &mut state,
        "content",
        "def main():\n    __jev_pending__\n",
        Some(json!({ "slot": "body", "production": "Expr", "symbols": [] })),
    )?;
    let current = live(&state);
    assert_eq!(current.card.status, ToolStatus::Generating);
    assert_eq!(current.path.as_deref(), Some("app.py"));
    assert_eq!(
        current.source.as_deref(),
        Some("def main():\n    __jev_pending__\n")
    );
    assert_eq!(current.slot.as_deref(), Some("body"));
    assert_eq!(transcript::live_phase(current), "generating content");
    let args = json!({ "path": "app.py", "content": "def main():\n    pass\n" });
    apply(
        &mut state,
        "tool_start",
        json!({ "tool": "write_file", "args": args }),
    )?;
    assert_eq!(transcript::live_phase(live(&state)), "running write_file");
    apply(
        &mut state,
        "tool_end",
        record(
            "write_file",
            args,
            true,
            "Wrote 22 bytes to app.py.",
            Value::Null,
        ),
    )?;
    assert!(state.live.is_none());
    assert_eq!(tools(&state).len(), 1);
    Ok(())
}

#[test]
fn updates_and_host_commands_render_but_do_not_inflate_run_facts() -> TestResult {
    let mut state = start()?;
    apply(
        &mut state,
        "input",
        json!({ "instruction": "Also add tests." }),
    )?;
    state.apply_session(&SessionEvent::HostCommand {
        command: "ls".to_owned(),
    });
    apply(
        &mut state,
        "tool_output",
        json!({ "stream": "stdout", "text": "a\nb\n" }),
    )?;
    apply(
        &mut state,
        "tool_end",
        record(
            "bash",
            json!({ "command": "ls" }),
            true,
            "a\nb\n",
            json!({ "exitCode": 0 }),
        ),
    )?;
    assert!(matches!(
        state.items.as_slice(),
        [Item::Prompt(_), Item::Update(_), Item::Tool(_)]
    ));
    let cards = tools(&state);
    assert!(cards[0].host);
    assert_eq!(cards[0].status, ToolStatus::Done);
    assert_eq!(
        cards[0].body,
        Some(Body::Output {
            lines: vec!["a".to_owned(), "b".to_owned()],
            remaining: 0
        })
    );
    assert!(state.records.is_empty());
    Ok(())
}

#[test]
fn a_root_step_clears_stale_unit_and_candidate_before_pairing() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    text(
        &mut state,
        "content",
        "source",
        Some(
            json!({ "slot": "function_body", "production": "return", "unit": "area", "candidate": 1, "symbols": [] }),
        ),
    )?;
    text(
        &mut state,
        "content",
        "source",
        Some(json!({ "slot": "module_body", "production": "Expr", "symbols": [] })),
    )?;
    apply(
        &mut state,
        "decision",
        json!({ "model": "m", "choice": "Expr", "confidence": 0.9, "field": "content", "slot": "module_body", "options": [{ "label": "Expr", "probability": 0.9 }, { "label": "Assign", "probability": 0.1 }] }),
    )?;
    assert_eq!(live(&state).unit, None);
    assert_eq!(live(&state).candidate, None);
    assert_eq!(
        live(&state)
            .decision
            .as_ref()
            .map(|decision| (decision.choice.as_str(), decision.options.len())),
        Some(("Expr", 2))
    );
    Ok(())
}

#[test]
fn grid_updates_fold_cells_within_a_round_and_reset_at_the_next_round() -> TestResult {
    let mut state = start()?;
    apply(&mut state, "action", json!({ "tool": "write_file" }))?;
    for (round, completed, cells, expected) in [
        (1, 2, vec![(0, "x"), (4, "=")], "x··\n·=·"),
        (1, 3, vec![(1, " ")], "x ·\n·=·"),
        (2, 1, vec![(5, "1")], "···\n··1"),
    ] {
        let cells: Vec<Value> = cells.iter().map(|(index, value)| json!({ "index": index, "row": index / 3, "column": index % 3, "value": value, "score": 1, "probabilities": {} })).collect();
        apply(
            &mut state,
            "text",
            json!({ "field": "content", "bytes": 0, "done": false, "decoder": "grid", "step": round, "cursor": { "row": 0, "column": 0, "offset": 0 }, "change": { "grid": { "rows": 2, "columns": 3, "round": round, "completed": completed, "total": 6, "cells": cells } } }),
        )?;
        assert_eq!(live(&state).source.as_deref(), Some(expected));
        assert_eq!(
            state.strip(),
            format!("grid · round {round} · {completed}/6 cells · 0 req")
        );
    }
    Ok(())
}

#[test]
fn awaiting_multi_line_commands_keep_each_line_and_writes_show_a_pending_hint() -> TestResult {
    let mut state = start()?;
    state.apply_session(&SessionEvent::Permission {
        tool: "bash".to_owned(),
        args: serde_json::from_value(json!({ "command": "echo one\necho two\necho three" }))?,
    });
    assert_eq!(live(&state).card.target, "echo one …");
    assert_eq!(
        live(&state).card.body,
        Some(Body::Output {
            lines: vec![
                "echo one".to_owned(),
                "echo two".to_owned(),
                "echo three".to_owned()
            ],
            remaining: 0
        })
    );
    let mut state = start()?;
    state.apply_session(&SessionEvent::Permission {
        tool: "write_file".to_owned(),
        args: serde_json::from_value(json!({ "path": "a.py", "content": "print(1)" }))?,
    });
    assert!(
        matches!(&live(&state).card.body, Some(Body::Source { hint, .. }) if hint == "written after approval")
    );
    Ok(())
}

#[test]
fn resumed_starts_carry_requests_and_only_the_first_start_shows_the_prompt() -> TestResult {
    let mut state = Transcript::new();
    let data = json!({ "schema": 1, "prompt": "Write hello.py", "workspace": "/ws", "decoder": "dynamic", "limits": { "turns": 50, "requests": 512 }, "journal": null, "resume": { "from": "old", "turns": 3, "requests": 8 } });
    state.apply(&event("start", data, 0, 0)?);
    assert_eq!(state.requests, 8);
    assert_eq!(
        state.items,
        [
            Item::Prompt("Write hello.py".to_owned()),
            Item::Resume("resumed from old at turn 4 with 8 requests carried".to_owned())
        ]
    );
    state.apply(&event("start", json!({ "schema": 1, "prompt": "Write hello.py", "workspace": "/ws", "decoder": "dynamic", "limits": { "turns": 50, "requests": 512 }, "journal": null }), 0, 0)?);
    assert_eq!(
        state
            .items
            .iter()
            .filter(|item| matches!(item, Item::Prompt(_)))
            .count(),
        1
    );
    assert_eq!(
        state.items.last(),
        Some(&Item::Resume(
            "the run continued from an earlier journal".to_owned()
        ))
    );
    Ok(())
}

#[test]
fn search_progress_does_not_replace_the_generated_source_or_slot() -> TestResult {
    let mut state = start()?;
    text(&mut state, "content", "original", None)?;
    apply(
        &mut state,
        "text",
        json!({ "field": "content", "bytes": 0, "done": false, "change": { "replace": "candidate" }, "decoder": "search", "step": 1, "cursor": { "row": 0, "column": 0, "offset": 0 }, "ast": { "slot": "body", "production": "Expr", "symbols": [], "unit": "main", "candidate": 2, "kept": false, "reason": "invalid" } }),
    )?;
    assert_eq!(live(&state).source.as_deref(), Some("original"));
    assert_eq!(live(&state).slot, None);
    assert_eq!(
        live(&state).search.as_deref(),
        Some("main · candidate 2 · dropped (invalid)")
    );
    Ok(())
}

#[test]
fn transcript_and_records_are_send() {
    fn send<T: Send>() {}
    send::<Transcript>();
    send::<ToolRecord>();
}
