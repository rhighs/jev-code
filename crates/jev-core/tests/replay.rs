use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jev_core::harness::{HarnessOptions, JournalDirectory};
use jev_core::print::{PrintOptions, print_run};
use jev_core::replay::{self, ResumeOptions};
use jev_core::run_context;
use jev_core::transcript::{Item, Transcript};
use jev_core::types::{
    EventBody, Fields, HarnessEvent, JournalTimestamp, RunStatus, Tool, ToolEffect, ToolResult,
};
use jev_sdk::testing::{ScriptedProvider, choice_answer, response};
use jev_sdk::{Error, Result, Signal};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn text(&self) -> Result<String> {
        let bytes = self
            .0
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?
            .clone();
        String::from_utf8(bytes).map_err(|error| Error::failed(error.to_string()))
    }
}

fn event(kind: &str, data: Value, turn: u64) -> Result<HarnessEvent> {
    Ok(serde_json::from_value(
        json!({"type":kind,"data":data,"runId":"run-1","timestamp":"t","elapsedMs":turn*10,"turn":turn}),
    )?)
}

fn start(workspace: &Path) -> Result<HarnessEvent> {
    event(
        "start",
        json!({"schema":1,"prompt":"Write hello into hello.txt and print it.","workspace":workspace,"decoder":"dynamic","limits":{"turns":50,"requests":512},"journal":null}),
        0,
    )
}

fn turn(number: u64) -> Result<HarnessEvent> {
    event("turn", json!({"files":0,"plan":"continue"}), number)
}

fn turn_end(number: u64, requests: u64) -> Result<HarnessEvent> {
    event(
        "turn_end",
        json!({"durationMs":5,"elapsedMs":number*10,"requests":requests}),
        number,
    )
}

fn end(status: &str, number: u64) -> Result<HarnessEvent> {
    event(
        "end",
        json!({"status":status,"summary":"Done.","modelSummary":null,"turns":number,"requests":10,"usage":{"inputTokens":1,"outputTokens":1},"startedAt":0,"endedAt":0,"durationMs":10}),
        number,
    )
}

fn tool_start(name: &str, number: u64) -> Result<HarnessEvent> {
    event(
        "tool_start",
        json!({"tool":name,"args":{"path":"a.txt"}}),
        number,
    )
}

fn tool_end(name: &str, number: u64) -> Result<HarnessEvent> {
    event(
        "tool_end",
        json!({"turn":number,"tool":name,"args":{"path":"a.txt"},"result":{"ok":true,"output":"ok"}}),
        number,
    )
}

async fn write_journal(path: &Path, events: &[HarnessEvent]) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut text = String::new();
    for event in events {
        text.push_str(&serde_json::to_string(event)?);
        text.push('\n');
    }
    tokio::fs::write(path, text).await?;
    Ok(())
}

fn resume(path: &Path, workspace: &Path) -> ResumeOptions {
    ResumeOptions {
        journal_path: path.to_path_buf(),
        workspace: workspace.to_path_buf(),
        effect_of: Box::new(|name| match name {
            "bash" => Some(ToolEffect::Shell),
            "write_file" => Some(ToolEffect::Write),
            "read_file" => Some(ToolEffect::Read),
            _ => None,
        }),
    }
}

fn assert_send<T: Send>(_: &T) {}

#[tokio::test]
async fn unpatched_typescript_fixture_replays_with_legacy_schema_warning() -> Result<()> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/events-baseline.jsonl");
    let events = replay::read_journal(&path).await?;
    assert_eq!(events.len(), 59);
    assert!(
        replay::check_schema(&events)?
            .is_some_and(|warning| warning.contains("schema 0 predates schema 1"))
    );
    assert!(
        matches!(&events.last().ok_or_else(|| Error::failed("missing end"))?.body, EventBody::End(data) if data.started_at == JournalTimestamp::Millis(0) && data.ended_at == JournalTimestamp::Millis(0))
    );
    for event in &events {
        let encoded = serde_json::to_string(event)?;
        let decoded: HarnessEvent = serde_json::from_str(&encoded)?;
        assert_eq!(*event, decoded);
    }
    let out = Buffer::default();
    let err = Buffer::default();
    let mut stdout = out.clone();
    let signal = Signal::never();
    let run = replay::replay_plain(
        &events,
        &mut stdout,
        Box::new(err.clone()),
        false,
        0.0,
        &signal,
    );
    assert_send(&run);
    run.await?;
    assert!(err.text()?.contains("✓ write_file hello.txt"));
    assert!(err.text()?.contains("✓ bash cat hello.txt"));
    assert!(out.text()?.contains("[completed]"));
    Ok(())
}

#[tokio::test]
async fn print_run_and_journal_replay_have_identical_output() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().canonicalize()?;
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let label = if state["completionCheck"] == true {
                    "complete"
                } else if state["task"]["turn"] == 1 {
                    "write_file"
                } else {
                    "finish"
                };
                (
                    key.clone(),
                    choice_answer(
                        label,
                        &question["criteria"]
                            .as_object()
                            .unwrap()
                            .keys()
                            .map(|key| (key.as_str(), f64::from(key == label)))
                            .collect::<Vec<_>>(),
                    ),
                )
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let tool = Tool {
        name: "write_file".to_owned(),
        description: "Write hello.txt.".to_owned(),
        fields: Fields::new(),
        effect: ToolEffect::Write,
        handler: Arc::new(|_, context| {
            Box::pin(async move {
                std::fs::write(context.workspace.join("hello.txt"), "hello\n")?;
                Ok(ToolResult::ok("Wrote hello.txt."))
            })
        }),
    };
    let mut harness = HarnessOptions::new(&workspace, provider);
    harness.tools = Some(vec![tool]);
    harness.journal_directory = JournalDirectory::Default;
    let live_out = Buffer::default();
    let live_err = Buffer::default();
    let result = print_run(PrintOptions {
        harness,
        prompt: "Write hello.txt.".to_owned(),
        stdout: Box::new(live_out.clone()),
        stderr: Box::new(live_err.clone()),
        stderr_is_tty: false,
        yes: true,
        confirm_writes: false,
        json: false,
        signal: Signal::never(),
        confirm: None,
    })
    .await?;
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    let path = replay::find_journal(&workspace, &result.id)
        .await?
        .ok_or_else(|| Error::failed("journal missing"))?;
    assert_eq!(
        path,
        workspace
            .join(".jev/runs")
            .join(format!("{}.jsonl", result.id))
    );
    let events = replay::read_journal(&path).await?;
    assert_eq!(replay::check_schema(&events)?, None);
    let out = Buffer::default();
    let err = Buffer::default();
    replay::replay_plain(
        &events,
        &mut out.clone(),
        Box::new(err.clone()),
        false,
        0.0,
        &Signal::never(),
    )
    .await?;
    assert_eq!(out.text()?, live_out.text()?);
    assert_eq!(err.text()?, live_err.text()?);
    Ok(())
}

#[tokio::test]
async fn resolves_eval_and_explicit_paths_and_handles_missing_ids() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join(".jev/eval/journals/hello/abc.jsonl");
    write_journal(&path, &[]).await?;
    assert_eq!(
        replay::find_journal(root.path(), "abc").await?,
        Some(path.clone())
    );
    assert_eq!(
        replay::find_journal(root.path(), &path.to_string_lossy()).await?,
        Some(path)
    );
    assert_eq!(replay::find_journal(root.path(), "missing").await?, None);
    Ok(())
}

#[test]
fn rejects_future_schemas_and_missing_start_events() -> Result<()> {
    let mut first = start(Path::new("/ws"))?;
    if let EventBody::Start(data) = &mut first.body {
        data.schema = 2;
    }
    let message = replay::check_schema(&[first])
        .err()
        .ok_or_else(|| Error::failed("future schema accepted"))?
        .to_string();
    assert!(message.contains("schema 2") && message.contains("schema 1"));
    assert!(replay::check_schema(&[]).is_err());
    assert!(replay::check_schema(&[turn(1)?]).is_err());
    Ok(())
}

#[test]
fn pacing_scales_and_caps_gaps_and_clamps_negative_time() -> Result<()> {
    let mut previous = turn(1)?;
    let mut current = turn(1)?;
    previous.elapsed_ms = 0;
    current.elapsed_ms = 500;
    assert_eq!(replay::gap_ms(&previous, &current, 1.0), 500.0);
    assert_eq!(replay::gap_ms(&previous, &current, 2.0), 250.0);
    current.elapsed_ms = 5000;
    assert_eq!(
        replay::gap_ms(&previous, &current, 1.0),
        replay::MAX_GAP_MS as f64
    );
    assert_eq!(replay::gap_ms(&previous, &current, 0.0), 0.0);
    assert_eq!(replay::gap_ms(&current, &previous, 1.0), 0.0);
    Ok(())
}

#[tokio::test]
async fn paced_and_pre_cancelled_replays_stop_without_a_summary() -> Result<()> {
    let events = [start(Path::new("/ws"))?, turn(500)?, end("completed", 501)?];
    let signal = Signal::timeout(30);
    let out = Buffer::default();
    let started = Instant::now();
    replay::replay_plain(
        &events,
        &mut out.clone(),
        Box::new(Buffer::default()),
        false,
        1.0,
        &signal,
    )
    .await?;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(out.text()?, "");
    let signal = Signal::timeout(0);
    let mut count = 0;
    replay::drive(
        &events,
        0.0,
        |_| {
            count += 1;
            Ok(())
        },
        &signal,
    )
    .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn resume_drops_a_torn_final_line_and_incomplete_turn() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().canonicalize()?;
    let path = workspace.join(".jev/runs/interrupted.jsonl");
    write_journal(
        &path,
        &[
            start(&workspace)?,
            turn(1)?,
            tool_start("write_file", 1)?,
            tool_end("write_file", 1)?,
            turn_end(1, 3)?,
            turn(2)?,
            tool_start("bash", 2)?,
            end("cancelled", 2)?,
        ],
    )
    .await?;
    let mut text = tokio::fs::read_to_string(&path).await?;
    text.push_str("{\"type\":\"turn\",\"data\":{\"files\":0,\"plan\":\"torn");
    tokio::fs::write(&path, text).await?;
    let options = resume(&path, &workspace);
    assert_send(&options);
    let plan = replay::prepare_resume(options);
    assert_send(&plan);
    let plan = plan.await?;
    assert_send(&plan);
    assert_eq!(plan.turn, 2);
    assert_eq!(plan.turns, 1);
    assert_eq!(plan.requests, 3);
    assert_eq!(plan.records.len(), 1);
    assert_eq!(plan.records[0].tool, "write_file");
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("final line was incomplete"))
    );
    assert!(
        plan.warnings
            .iter()
            .any(|warning| warning.contains("ignored 3 journal events"))
    );
    assert_eq!(plan.seed().requests, 3);
    assert_eq!(plan.plan, "continue");
    Ok(())
}

#[tokio::test]
async fn resume_refuses_middle_corruption_and_keeps_only_start_before_first_complete_turn()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("run.jsonl");
    write_journal(
        &path,
        &[start(root.path())?, turn(1)?, tool_start("bash", 1)?],
    )
    .await?;
    let read = replay::read_resumable_journal(&path).await?;
    assert_eq!(read.events.len(), 1);
    assert_eq!(read.truncated, 2);
    let text = tokio::fs::read_to_string(&path).await?;
    tokio::fs::write(&path, format!("invalid\n{text}")).await?;
    assert!(replay::read_resumable_journal(&path).await.is_err());
    assert!(replay::read_journal(&path).await.is_err());
    Ok(())
}

#[tokio::test]
async fn unmatched_shell_and_unknown_tools_are_refused_but_read_write_outcomes_are_unknown()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().canonicalize()?;
    let path = workspace.join("run.jsonl");
    for name in ["bash", "unknown", "read_file", "write_file"] {
        write_journal(
            &path,
            &[
                start(&workspace)?,
                turn(1)?,
                tool_start(name, 1)?,
                turn_end(1, 1)?,
                end("cancelled", 1)?,
            ],
        )
        .await?;
        let result = replay::prepare_resume(resume(&path, &workspace)).await;
        if matches!(name, "bash" | "unknown") {
            let message = result
                .err()
                .ok_or_else(|| Error::failed("unsafe resume accepted"))?
                .to_string();
            assert!(message.contains(name) && message.contains("effect cannot be verified"));
        } else {
            let plan = result?;
            assert_eq!(plan.records.len(), 1);
            assert!(!plan.records[0].result.ok);
            assert!(plan.records[0].result.output.contains("Unknown outcome"));
            assert!(
                plan.warnings
                    .iter()
                    .any(|warning| warning.contains("has no journaled result"))
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn resume_allows_blocked_but_rejects_completed_wrong_workspace_eval_and_new_schema()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().canonicalize()?;
    let path = workspace.join("run.jsonl");
    write_journal(
        &path,
        &[
            start(&workspace)?,
            turn(1)?,
            turn_end(1, 2)?,
            end("blocked", 1)?,
        ],
    )
    .await?;
    let plan = replay::prepare_resume(resume(&path, &workspace)).await?;
    assert_eq!(plan.from, "run-1");
    assert_eq!(plan.turn, 2);
    assert!(plan.prompt.contains("hello.txt"));
    write_journal(
        &path,
        &[
            start(&workspace)?,
            turn(1)?,
            turn_end(1, 2)?,
            end("completed", 1)?,
        ],
    )
    .await?;
    assert!(
        replay::prepare_resume(resume(&path, &workspace))
            .await
            .err()
            .is_some_and(|error| error.to_string().contains("already completed"))
    );
    write_journal(
        &path,
        &[start(Path::new("/other"))?, turn(1)?, turn_end(1, 2)?],
    )
    .await?;
    assert!(
        replay::prepare_resume(resume(&path, &workspace))
            .await
            .err()
            .is_some_and(|error| error.to_string().contains("belongs to workspace"))
    );
    let eval = workspace.join(".jev/eval/journals/hello/run.jsonl");
    write_journal(&eval, &[start(&workspace)?]).await?;
    assert!(
        replay::prepare_resume(resume(&eval, &workspace))
            .await
            .err()
            .is_some_and(|error| error.to_string().contains("eval journal"))
    );
    let mut first = start(&workspace)?;
    if let EventBody::Start(data) = &mut first.body {
        data.schema = 2;
    }
    write_journal(&path, &[first]).await?;
    assert!(
        replay::prepare_resume(resume(&path, &workspace))
            .await
            .err()
            .is_some_and(|error| error.to_string().contains("supported schema 1"))
    );
    Ok(())
}

#[tokio::test]
async fn resume_rebuilds_decision_ids_alternatives_and_chained_usage() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().canonicalize()?;
    let path = workspace.join("run.jsonl");
    let mut first = start(&workspace)?;
    if let EventBody::Start(data) = &mut first.body {
        data.resume = Some(jev_core::types::ResumeInfo {
            from: "first".to_owned(),
            turns: 10,
            requests: 100,
        });
    }
    let decision = event(
        "decision",
        json!({"model":"m","choice":"value_0","confidence":0.6,"options":[{"label":"value_0","probability":0.6},{"label":"value_1","probability":0.4}],"decisionId":4,"nearTie":true,"field":"content","phase":"ast","slot":"string","unit":"greet"}),
        11,
    )?;
    write_journal(
        &path,
        &[
            first,
            turn(11)?,
            decision,
            turn_end(11, 5)?,
            end("cancelled", 11)?,
        ],
    )
    .await?;
    let plan = replay::prepare_resume(resume(&path, &workspace)).await?;
    assert_eq!((plan.turn, plan.turns, plan.requests), (12, 11, 105));
    assert_eq!(plan.decisions.len(), 1);
    let decision = &plan.decisions[0];
    assert_eq!(decision.decision_id, 4);
    assert_eq!(
        decision.scope,
        run_context::attempt_scope("content", Some("greet"), None, None)
    );
    assert_eq!(decision.question_key, "string");
    assert_eq!(decision.chosen, "value_0");
    assert_eq!(decision.alternatives.len(), 2);
    assert!(decision.near_tie);
    Ok(())
}

#[tokio::test]
async fn latest_journal_uses_mtime_then_name_and_ignores_directories() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert_eq!(replay::find_latest_journal(root.path()).await?, None);
    let older = root.path().join(".jev/runs/older.jsonl");
    let newer = root.path().join(".jev/runs/newer.jsonl");
    write_journal(&older, &[]).await?;
    write_journal(&newer, &[]).await?;
    std::fs::File::open(&older)?.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))?;
    std::fs::File::open(&newer)?.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2))?;
    std::fs::create_dir(root.path().join(".jev/runs/directory.jsonl"))?;
    assert_eq!(
        replay::find_latest_journal(root.path()).await?,
        Some(newer.clone())
    );
    std::fs::remove_file(newer)?;
    assert_eq!(replay::find_latest_journal(root.path()).await?, Some(older));
    Ok(())
}

#[tokio::test]
async fn resumed_replay_shows_marker_and_seeds_request_counter() -> Result<()> {
    let mut first = start(Path::new("/ws"))?;
    if let EventBody::Start(data) = &mut first.body {
        data.resume = Some(jev_core::types::ResumeInfo {
            from: "abc".to_owned(),
            turns: 4,
            requests: 9,
        });
    }
    let events = [
        first,
        event(
            "decision",
            json!({"model":"m","choice":"write_file","confidence":1,"options":[{"label":"write_file","probability":1}]}),
            5,
        )?,
        turn_end(5, 1)?,
        end("completed", 5)?,
    ];
    let mut state = Transcript::new();
    for event in &events {
        state.apply(event);
    }
    assert!(matches!(
        state.items.as_slice(),
        [Item::Prompt(_), Item::Resume(_), Item::Summary(_)]
    ));
    assert_eq!(state.requests, 10);
    let out = Buffer::default();
    let err = Buffer::default();
    replay::replay_plain(
        &events,
        &mut out.clone(),
        Box::new(err.clone()),
        false,
        0.0,
        &Signal::never(),
    )
    .await?;
    assert!(
        err.text()?
            .contains("resumed from abc at turn 5 with 9 requests carried")
    );
    assert!(out.text()?.contains("5/50 turns"));
    assert!(out.text()?.contains("10/512 requests"));
    Ok(())
}

#[tokio::test]
async fn text_events_write_one_byte_count_for_tokens_and_ast_and_replay_source() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let path = workspace.path().join("text.jsonl");
    let mut events = Vec::new();
    for decoder in ["grid", "ast"] {
        let mut value = json!({"field":"content","bytes":5,"done":false,"change":{"replace":"hello"},"decoder":decoder,"step":1,"cursor":{"row":0,"column":5,"offset":5}});
        if decoder == "ast" {
            value["ast"] = json!({"production":"Expr","slot":"body","symbols":[]});
        }
        let mut event = event("text", value, 1)?;
        if let EventBody::Text(data) = &mut event.body {
            data.progress.bytes = Some(5);
        }
        let encoded = serde_json::to_string(&event)?;
        assert_eq!(encoded.matches("\"bytes\"").count(), 1);
        events.push(event);
    }
    write_journal(&path, &events).await?;
    let decoded = replay::read_journal(&path).await?;
    assert_eq!(decoded.len(), 2);
    for event in &decoded {
        assert!(
            matches!(&event.body, EventBody::Text(data) if data.bytes == 5 && data.progress.bytes.is_none())
        );
        let mut state = Transcript::new();
        state.apply(event);
        assert_eq!(
            state.live.as_ref().and_then(|live| live.source.as_deref()),
            Some("hello")
        );
    }
    Ok(())
}

#[test]
fn baseline_text_events_round_trip_byte_for_byte() -> Result<()> {
    let mut count = 0;
    for line in include_str!("../../../test/fixtures/events-baseline.jsonl").lines() {
        let event: HarnessEvent = serde_json::from_str(line)?;
        if matches!(event.body, EventBody::Text(_)) {
            assert_eq!(serde_json::to_string(&event)?, line);
            count += 1;
        }
    }
    assert!(count > 0);
    Ok(())
}
