use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use jev_sdk::testing::{ScriptedProvider, noul_answer, response};
use serde_json::{Value, json};

use super::tests::{choose, options, probe};
use super::*;
use crate::decision_context::MAX_DECISION_REQUEST_BYTES;
use crate::types::{EventBody, Field, Fields, ToolEffect, ToolResult};

#[tokio::test]
async fn over_budget_field_is_recorded_without_sending_the_field_request() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        assert!(state.get("field").is_none());
        let label = if state["completionCheck"] == true {
            "complete"
        } else if state["task"]["turn"] == 1 {
            "probe"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.fields = Fields::from_iter([(
        "mode".to_owned(),
        Field {
            description: "M".repeat(14_000),
            kind: FieldKind::Enum {
                choices: IndexMap::from_iter([
                    ("fast".to_owned(), "Fast".to_owned()),
                    ("slow".to_owned(), "Slow".to_owned()),
                ]),
            },
        },
    )]);
    tool.handler = Arc::new(|_, _| Box::pin(async { panic!("Oversized field executed") }));
    let result = Harness::new(options(root.path(), provider, vec![tool]))
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.records.len(), 1);
    assert!(
        result.records[0]
            .result
            .output
            .contains("Field decision size failure: path=field, field=mode")
    );
    assert!(!result.records[0].result.ok);
}

#[tokio::test]
async fn three_oversized_completion_checks_are_failed_records_without_provider_requests() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        assert!(state.get("completionCheck").is_none());
        let label = if state["task"]["turn"].as_u64().unwrap() % 2 == 1 {
            "probe"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.effect = ToolEffect::Shell;
    tool.handler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(ToolResult::ok("done")
                .with_data(serde_json::from_value(json!({"blob": "x".repeat(30_000)}))?))
        })
    });
    let result = Harness::new(options(root.path(), provider, vec![tool]))
        .unwrap()
        .run("Probe then finish.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert_eq!(
        result
            .records
            .iter()
            .filter(|record| record.tool == "finish")
            .count(),
        3
    );
    assert!(result.summary.contains("3 of them were size failures"));
    assert!(
        result
            .records
            .iter()
            .filter(|record| record.tool == "finish")
            .all(|record| record.result.output.contains("path=completion"))
    );
}

#[tokio::test]
async fn failure_feedback_survives_compaction_and_long_runs_keep_all_requests_under_cap() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let mut tool = probe();
    tool.effect = ToolEffect::Write;
    tool.handler = Arc::new(move |_, _| {
        let turn = observed.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            Ok(if turn == 6 {
                ToolResult::fail(format!(
                    "ERROR: missing module frobnicate\n{}",
                    "x".repeat(5000)
                ))
            } else {
                ToolResult::ok(format!(
                    "probe {turn} {}",
                    "x".repeat(if turn <= 12 { 5000 } else { 200 })
                ))
            })
        })
    });
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        assert!(
            serde_json::to_vec(&json!({"state": state, "questions": questions}))
                .unwrap()
                .len()
                <= MAX_DECISION_REQUEST_BYTES
        );
        if state["task"]["turn"] == 7 {
            assert!(state["recent"].as_array().unwrap().iter().any(|record| {
                record["result"]["ok"] == false
                    && record["result"]["output"]
                        .as_str()
                        .unwrap()
                        .contains("missing module frobnicate")
            }));
        }
        let label = if state["completionCheck"] == true {
            "complete"
        } else if state["task"]["turn"] == 60 {
            "finish"
        } else {
            "probe"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let mut config = options(root.path(), provider, vec![tool]);
    config.max_turns = 60;
    let result = Harness::new(config)
        .unwrap()
        .run("Keep probing until done.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.turns, 60);
    assert_eq!(result.requests, 61);
    assert_eq!(calls.load(Ordering::SeqCst), 59);
}

#[tokio::test]
async fn completion_excludes_old_conversations_and_rejected_finish_records() {
    let root = tempfile::tempdir().unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&checks);
    let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
        let label = if state["completionCheck"] == true {
            assert!(state.get("conversation").is_none());
            assert!(
                state["recent"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|record| record["tool"] != "finish")
            );
            assert!(
                !serde_json::to_string(state)
                    .unwrap()
                    .contains("Previous blocked task")
            );
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                "continue"
            } else {
                "complete"
            }
        } else if state["task"]["turn"] == 2 {
            assert_eq!(
                state["recent"].as_array().unwrap().last().unwrap()["tool"],
                "finish"
            );
            assert!(questions["selection"]["criteria"].get("finish").is_none());
            "probe"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.effect = ToolEffect::Shell;
    let harness = Harness::new(options(root.path(), provider, vec![tool])).unwrap();
    harness
        .session
        .lock()
        .unwrap()
        .conversation
        .push(Conversation {
            prompt: "Previous blocked task".to_owned(),
            status: RunStatus::Blocked,
            summary: "Missing a credential".to_owned(),
        });
    let result = harness.run("Inspect current task.", None).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(checks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn intermediate_completion_probabilities_are_rejected_at_strict_thresholds() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let key = questions.as_object().unwrap().keys().next().unwrap();
        let answer = if state["completionCheck"] == true {
            noul_answer(0.5)
        } else {
            choose(
                if state["task"]["turn"].as_u64().unwrap() % 2 == 1 {
                    "finish"
                } else {
                    "probe"
                },
                &questions[key],
            )
        };
        Ok(response(json!({key: answer})))
    }));
    let mut tool = probe();
    tool.effect = ToolEffect::Shell;
    let mut config = options(root.path(), provider, vec![tool]);
    config.completion_threshold = Some(0.8);
    let result = Harness::new(config)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert!(
        result
            .records
            .iter()
            .filter(|record| record.tool == "finish")
            .all(|record| record.result.output.contains("probability 0.5"))
    );
    assert_eq!(
        result
            .records
            .iter()
            .filter(|record| record.tool == "finish")
            .count(),
        3
    );
}

#[tokio::test]
async fn completion_input_arrival_prevents_stale_completion() {
    let root = tempfile::tempdir().unwrap();
    let owner = Arc::new(Mutex::new(std::sync::Weak::<Harness>::new()));
    let during_check = Arc::clone(&owner);
    let checks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&checks);
    let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
        let label = if state["completionCheck"] == true {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                during_check
                    .lock()
                    .unwrap()
                    .upgrade()
                    .unwrap()
                    .enqueue("Inspect again before finishing.")
                    .unwrap();
            }
            "complete"
        } else if state["task"]["turn"] == 2 {
            assert_eq!(
                state["task"]["updates"],
                json!(["Inspect again before finishing."])
            );
            "probe"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let harness = Arc::new(Harness::new(options(root.path(), provider, vec![probe()])).unwrap());
    *owner.lock().unwrap() = Arc::downgrade(&harness);
    let result = harness.run("Inspect.", None).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(result.turns, 3);
    assert!(
        result.records[0]
            .result
            .output
            .contains("New user instructions arrived")
    );
}

struct PendingProvider;

impl DecisionProvider for PendingProvider {
    fn decide<'a>(
        &'a self,
        _: &'a Value,
        _: &'a Value,
        _: &'a Signal,
    ) -> BoxFuture<'a, std::result::Result<Value, jev_sdk::ApiError>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn deadline_cancels_an_inflight_model_request() {
    let root = tempfile::tempdir().unwrap();
    let mut config = options(root.path(), Arc::new(PendingProvider), vec![probe()]);
    config.max_run_ms = 40;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::new(config).unwrap().run("Inspect.", None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.summary, "Run time budget exhausted.");
    assert_eq!(result.requests, 1);
    assert_eq!(result.turn_timings.len(), 1);
}

#[tokio::test]
async fn repeated_max_tokens_failure_stops_after_one_retry() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
        if state["completionCheck"] == true {
            observed.fetch_add(1, Ordering::SeqCst);
            return Err(jev_sdk::ApiError::Status {
                status: 422,
                message: "max_tokens_exceeded: still over budget".to_owned(),
                request_id: None,
            });
        }
        Ok(response(
            json!({"selection": choose("finish", &questions["selection"])}),
        ))
    }));
    let result = Harness::new(options(root.path(), provider, Vec::new()))
        .unwrap()
        .run("Finish.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.summary.contains("still over budget"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unattributed_python_traceback_adds_one_note_without_repair_writes() {
    let root = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let label = if state["completionCheck"] == true {
            "complete"
        } else if state["task"]["turn"] == 1 {
            "probe"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.effect = ToolEffect::Shell;
    tool.handler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(ToolResult::fail(
                "Traceback (most recent call last):\n  File \"<string>\", line 1\nValueError: boom",
            ))
        })
    });
    let mut config = options(root.path(), provider, vec![tool]);
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert!(!result.records[0].result.ok);
    let events = events.lock().unwrap();
    assert_eq!(events.iter().filter(|event| matches!(&event.body, EventBody::Input(input) if input.instruction.contains("could not be attributed"))).count(), 1);
}

#[tokio::test]
async fn resumed_request_budget_stops_before_selecting_or_executing() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::new(Vec::new());
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        vec![probe()],
    );
    config.max_requests = 2;
    config.resume = Some(ResumeSeed {
        from: "previous".to_owned(),
        turn: 2,
        turns: 1,
        requests: 2,
        records: Vec::new(),
        plan: String::new(),
        decisions: Vec::new(),
    });
    let result = Harness::new(config)
        .unwrap()
        .run("Continue.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.requests, 2);
    assert_eq!(provider.calls(), 0);
    assert!(result.records.is_empty());
}
