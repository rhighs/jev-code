use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Conversation, Harness, HarnessOptions, JournalDirectory, ResumeSeed, Verification};
use crate::client::{ApiError, DecisionProvider};
use crate::decision_context::MAX_DECISION_REQUEST_BYTES;
use crate::error::Error;
use crate::signal::{AbortController, Signal};
use crate::testing::{ScriptedProvider, choice_answer, noul_answer, response};
use crate::tools::built_in_tools;
use crate::types::{
    EventBody, Field, FieldKind, Fields, RunStatus, Tool, ToolArgs, ToolEffect, ToolRecord,
    ToolResult,
};

pub(super) fn choose(label: &str, question: &Value) -> Value {
    let probabilities: Vec<_> = question["criteria"]
        .as_object()
        .unwrap()
        .keys()
        .map(|key| (key.as_str(), f64::from(key == label)))
        .collect();
    choice_answer(label, &probabilities)
}

pub(super) fn options(root: &Path, provider: Arc<dyn DecisionProvider>) -> HarnessOptions {
    let mut options = HarnessOptions::new(root, provider);
    options.journal_directory = JournalDirectory::Disabled;
    options
}

pub(super) fn probe() -> Tool {
    Tool {
        name: "probe".to_owned(),
        description: "Inspect the requested result.".to_owned(),
        fields: Fields::new(),
        effect: ToolEffect::Read,
        handler: Arc::new(|_, _| {
            Box::pin(async move { Ok(ToolResult::ok("Observed the result.")) })
        }),
    }
}

fn finish_provider() -> Arc<ScriptedProvider> {
    ScriptedProvider::responder(Box::new(|state, questions| {
        let label = if state["completionCheck"] == true {
            "complete"
        } else {
            "finish"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }))
}

fn shell_probe() -> Tool {
    Tool {
        effect: ToolEffect::Shell,
        ..probe()
    }
}

fn text_tool() -> Tool {
    Tool {
        name: "write_text".to_owned(),
        description: "Write exactly the requested text.".to_owned(),
        fields: Fields::from_iter([(
            "content".to_owned(),
            Field {
                description: "Exact text content.".to_owned(),
                kind: FieldKind::String {
                    max_bytes: Some(100),
                    allow_empty: None,
                },
            },
        )]),
        effect: ToolEffect::Write,
        ..probe()
    }
}

fn standard_answer(state: &Value, question: &Value, tool: &str) -> Value {
    choose(
        if state["completionCheck"] == true {
            "complete"
        } else if state["task"]["turn"] == 1 {
            tool
        } else {
            "finish"
        },
        question,
    )
}

fn max_tokens() -> ApiError {
    ApiError::Status {
        status: 422,
        message: "max_tokens_exceeded".to_owned(),
    }
}

#[tokio::test]
async fn selects_generates_runs_and_finishes_in_event_order() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let label = if state["completionCheck"] == true {
                    "complete"
                } else if state["task"]["turn"] == 1 {
                    "probe"
                } else {
                    "finish"
                };
                (key.clone(), choose(label, question))
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider);
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, vec![probe()])
        .unwrap()
        .run("Inspect the result.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.turns, 2);
    assert_eq!(result.requests, 3);
    assert_eq!(
        result
            .turn_timings
            .iter()
            .map(|timing| timing.requests)
            .sum::<u64>(),
        result.requests
    );
    let events = events.lock().unwrap();
    let names: Vec<_> = events.iter().map(|event| event.body.name()).collect();
    assert_eq!(
        names,
        [
            "start",
            "turn",
            "decision",
            "action",
            "tool_start",
            "tool_end",
            "turn_end",
            "turn",
            "decision",
            "action",
            "decision",
            "turn_end",
            "end"
        ]
    );
    assert!(matches!(&events[0].body, EventBody::Start(start) if start.schema == 1));
    assert!(events.iter().all(|event| event.run_id == result.id));
}

#[tokio::test]
async fn host_denial_has_no_tool_start_or_side_effect() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|_, questions| {
        Ok(response(
            json!({"selection": choose("probe", &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.handler = Arc::new(|_, _| Box::pin(async { panic!("Denied tool executed") }));
    let mut config = options(root.path(), provider);
    config.max_turns = 1;
    config.authorize = Some(Arc::new(|_, _, _| Box::pin(async { Ok(false) })));
    config.on_event = Some(Arc::new(|event| {
        Box::pin(async move {
            assert!(!matches!(event.body, EventBody::ToolStart(_)));
            Ok(())
        })
    }));
    let result = Harness::with_tools(config, vec![tool])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert!(!result.records[0].result.ok);
    assert!(result.records[0].result.output.contains("declined"));
}

#[tokio::test]
async fn pre_aborted_run_issues_no_requests() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::new(Vec::new());
    let controller = AbortController::new();
    controller.abort("Stop now.");
    let result = Harness::with_tools(
        options(
            root.path(),
            Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        ),
        vec![probe()],
    )
    .unwrap()
    .run("Inspect.", Some(&controller.signal()))
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.requests, 0);
    assert_eq!(provider.calls(), 0);
    assert_eq!(result.summary, "Stop now.");
}

#[tokio::test]
async fn malformed_action_fails_before_approval() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|_, _| {
        Ok(response(
            json!({"selection": choice_answer("missing", &[("probe", 1.0)])}),
        ))
    }));
    let mut config = options(root.path(), provider);
    config.authorize = Some(Arc::new(|_, _, _| {
        Box::pin(async { panic!("Invalid route authorized") })
    }));
    let result = Harness::with_tools(config, vec![probe()])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.records.is_empty());
}

#[tokio::test]
async fn verifier_failure_continues_once_then_stops_without_a_tool_failure_claim() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let label = if state["completionCheck"] == true {
            "complete"
        } else if questions["selection"]["criteria"].get("finish").is_some() {
            "finish"
        } else {
            "probe"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let mut config = options(root.path(), provider);
    config.verify = Some(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Verification {
                ok: false,
                reason: "Tests failed.".to_owned(),
            })
        })
    }));
    let result = Harness::with_tools(config, vec![shell_probe()])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        result
            .summary
            .contains("Verification failed after one continuation")
    );
    assert!(
        result
            .records
            .iter()
            .any(|record| record.tool == "finish" && !record.result.ok)
    );
}

#[tokio::test]
async fn verifier_errors_become_failed_verifications() {
    let root = tempfile::tempdir().unwrap();
    let mut config = options(root.path(), finish_provider());
    config.max_turns = 1;
    config.verify = Some(Arc::new(|_| {
        Box::pin(async { Err(Error::failed("verifier offline")) })
    }));
    let result = Harness::with_tools(config, Vec::new())
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert!(
        result.records[0]
            .result
            .output
            .contains("verifier failed: verifier offline")
    );
}

#[tokio::test]
async fn cancellation_interrupts_a_hanging_verifier_and_disposes_context() {
    let root = tempfile::tempdir().unwrap();
    let controller = Arc::new(AbortController::new());
    let abort = Arc::clone(&controller);
    let mut config = options(root.path(), finish_provider());
    config.verify = Some(Arc::new(move |_| {
        abort.abort("Stop verifying.");
        Box::pin(std::future::pending())
    }));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::with_tools(config, Vec::new())
            .unwrap()
            .run("Inspect.", Some(&controller.signal())),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.summary, "Stop verifying.");
}

#[tokio::test]
async fn deadline_interrupts_a_hanging_verifier() {
    let root = tempfile::tempdir().unwrap();
    let mut config = options(root.path(), finish_provider());
    config.max_run_ms = 80;
    config.verify = Some(Arc::new(|_| Box::pin(std::future::pending())));
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::with_tools(config, Vec::new())
            .unwrap()
            .run("Inspect.", None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.summary, "Run time budget exhausted.");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn failed_completion_stops_after_three_rejections_without_progress() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let label = if state["completionCheck"] == true {
            "continue"
        } else if questions["selection"]["criteria"].get("finish").is_some() {
            "finish"
        } else {
            "probe"
        };
        Ok(response(
            json!({"selection": choose(label, &questions["selection"])}),
        ))
    }));
    let result = Harness::with_tools(options(root.path(), provider), vec![shell_probe()])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.turns, 5);
    assert_eq!(
        result
            .records
            .iter()
            .filter(|record| record.tool == "finish")
            .count(),
        3
    );
    assert!(
        result
            .summary
            .contains("3 rejected completion checks without an implementation change")
    );
}

#[tokio::test]
async fn long_legal_prompt_is_compacted_before_action_selection() {
    let root = tempfile::tempdir().unwrap();
    let provider = finish_provider();
    let result = Harness::with_tools(
        options(
            root.path(),
            Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        ),
        Vec::new(),
    )
    .unwrap()
    .run(&format!("Inspect. {}", "x".repeat(31_000)), None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert!(
        provider
            .requests()
            .iter()
            .all(|(state, _)| state["task"]["prompt"].as_str().unwrap().len() < 31_000)
    );
}

#[tokio::test]
async fn unshrinkable_action_state_stops_before_request_or_approval() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::new(Vec::new());
    let mut tool = probe();
    tool.description = "x".repeat(20_000);
    let result = Harness::with_tools(
        options(
            root.path(),
            Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        ),
        vec![tool],
    )
    .unwrap()
    .run("Inspect.", None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.turns, 3);
    assert_eq!(provider.calls(), 0);
    assert!(result.summary.contains("three consecutive size failures"));
}

#[tokio::test]
async fn tool_failures_and_generation_limits_are_turn_local_but_provider_errors_are_fatal() {
    let root = tempfile::tempdir().unwrap();
    for failure in [
        Error::failed("Command failed"),
        Error::limit("Field generation exhausted"),
    ] {
        let message = failure.to_string();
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
        let limit = failure.is_limit();
        tool.handler = Arc::new(move |_, _| {
            let message = message.clone();
            Box::pin(async move {
                Err(if limit {
                    Error::limit(message)
                } else {
                    Error::failed(message)
                })
            })
        });
        let result = Harness::with_tools(options(root.path(), provider), vec![tool])
            .unwrap()
            .run("Inspect.", None)
            .await
            .unwrap();
        assert_eq!(result.status, RunStatus::Completed);
        assert_eq!(result.records.len(), 1);
        assert!(!result.records[0].result.ok);
    }
    let provider = ScriptedProvider::responder(Box::new(|_, _| {
        Err(ApiError::Connection("offline".to_owned()))
    }));
    let result = Harness::with_tools(options(root.path(), provider), vec![probe()])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.records.is_empty());
}

#[tokio::test]
async fn resume_carries_turns_requests_records_plan_and_decisions_without_replaying() {
    let root = tempfile::tempdir().unwrap();
    let provider = finish_provider();
    let record = ToolRecord {
        turn: 1,
        tool: "write_file".to_owned(),
        args: ToolArgs::new(),
        result: ToolResult::ok("Already written"),
        repair: None,
    };
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    );
    config.resume = Some(ResumeSeed {
        from: "previous".to_owned(),
        turn: 4,
        turns: 3,
        requests: 9,
        records: vec![record.clone()],
        plan: "Existing plan".to_owned(),
        decisions: Vec::new(),
    });
    let result = Harness::with_tools(config, Vec::new())
        .unwrap()
        .run("Continue.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.turns, 4);
    assert_eq!(result.requests, 11);
    assert_eq!(result.records, [record]);
    let requests = provider.requests();
    assert_eq!(requests[0].0["task"]["turn"], 4);
    assert_eq!(requests[0].0["plan"], "Existing plan");
    assert!(
        requests[0].0["rules"][0]
            .as_str()
            .unwrap()
            .contains("resumed from journal previous")
    );
}

#[tokio::test]
async fn exhausted_resume_reports_carried_turns_without_new_request_or_resume_hint() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::new(Vec::new());
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    );
    config.max_turns = 3;
    config.journal_directory = JournalDirectory::Default;
    config.resume = Some(ResumeSeed {
        from: "previous".to_owned(),
        turn: 4,
        turns: 3,
        requests: 9,
        records: Vec::new(),
        plan: String::new(),
        decisions: Vec::new(),
    });
    let result = Harness::with_tools(config, Vec::new())
        .unwrap()
        .run("Continue.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.turns, 3);
    assert_eq!(result.requests, 9);
    assert_eq!(provider.calls(), 0);
    assert!(result.summary.contains("--max-turns 4"));
    assert!(!result.summary.contains("Resume this run"));
    let journal =
        std::fs::read_to_string(root.path().join(format!(".jev/runs/{}.jsonl", result.id)))
            .unwrap();
    let end: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(end["turn"], 3);
}

#[tokio::test]
async fn journal_and_hook_receive_identical_ordered_events_with_private_permissions() {
    let root = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), finish_provider());
    config.journal_directory = JournalDirectory::Default;
    config.on_event = Some(Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, Vec::new())
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    let path = root.path().join(format!(".jev/runs/{}.jsonl", result.id));
    let journal: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(journal, *events.lock().unwrap());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        journal.last().unwrap()["data"]["usage"],
        json!({"inputTokens": 2, "outputTokens": 2})
    );
}

#[tokio::test]
async fn sequential_runs_share_conversation_but_dispose_distinct_run_contexts() {
    let root = tempfile::tempdir().unwrap();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&contexts);
    let mut tool = probe();
    tool.handler = Arc::new(move |_, context| {
        observed.lock().unwrap().push(context.run_context.clone());
        Box::pin(async { Ok(ToolResult::ok("Observed.")) })
    });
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
    let harness = Harness::with_tools(
        options(
            root.path(),
            Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        ),
        vec![tool],
    )
    .unwrap();
    for prompt in ["Inspect the file.", "retry!"] {
        assert_eq!(
            harness.run(prompt, None).await.unwrap().status,
            RunStatus::Completed
        );
    }
    let contexts = contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert!(
        contexts
            .iter()
            .all(|context| context.source_for("content").is_err())
    );
    assert!(provider.requests().iter().any(|(state, _)| {
        state["conversation"]
            .as_array()
            .is_some_and(|items| items.len() == 1)
            && state["task"]["prompt"] == "Inspect the file."
    }));
    harness.reset().unwrap();
    assert!(harness.session.lock().unwrap().conversation.is_empty());
}

#[tokio::test]
async fn active_run_rejects_another_run_observation_and_reset() {
    let root = tempfile::tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let observed = Arc::clone(&entered);
    let mut config = options(root.path(), finish_provider());
    config.verify = Some(Arc::new(move |_| {
        observed.notify_one();
        Box::pin(std::future::pending())
    }));
    let harness = Harness::with_tools(config, Vec::new()).unwrap();
    let controller = AbortController::new();
    let signal = controller.signal();
    let active = harness.run("Inspect.", Some(&signal));
    let checks = async {
        entered.notified().await;
        assert!(harness.run("Again.", None).await.is_err());
        assert!(harness.reset().is_err());
        assert!(
            harness
                .observe(ToolRecord {
                    turn: 0,
                    tool: "host".to_owned(),
                    args: ToolArgs::new(),
                    result: ToolResult::ok("host"),
                    repair: None
                })
                .is_err()
        );
        controller.abort("Done.");
    };
    let (result, ()) = tokio::join!(active, checks);
    assert_eq!(result.unwrap().status, RunStatus::Cancelled);
    assert!(harness.reset().is_ok());
}

#[tokio::test]
async fn new_input_during_approval_prevents_execution_and_reaches_the_next_turn() {
    let root = tempfile::tempdir().unwrap();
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
    let owner = Arc::new(Mutex::new(std::sync::Weak::<Harness>::new()));
    let during_approval = Arc::clone(&owner);
    let mut tool = probe();
    tool.handler = Arc::new(|_, _| Box::pin(async { panic!("Stale instruction executed") }));
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    );
    config.authorize = Some(Arc::new(move |_, _, _| {
        during_approval
            .lock()
            .unwrap()
            .upgrade()
            .unwrap()
            .enqueue("Do not execute that tool.")
            .unwrap();
        Box::pin(async { Ok(true) })
    }));
    let harness = Arc::new(Harness::with_tools(config, vec![tool]).unwrap());
    *owner.lock().unwrap() = Arc::downgrade(&harness);
    let result = harness.run("Inspect.", None).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert!(
        result.records[0]
            .result
            .output
            .contains("New user instructions")
    );
    assert!(
        provider
            .requests()
            .iter()
            .any(|(state, _)| state["task"]["updates"] == json!(["Do not execute that tool."]))
    );
}

#[test]
fn invalid_limits_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    let mut config = options(root.path(), finish_provider());
    config.max_turns = 0;
    assert!(Harness::new(config).is_err());
}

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
            kind: FieldKind::Number {
                min: None,
                max: None,
                default: Some(1.0),
            },
        },
    )]);
    tool.handler = Arc::new(|_, _| Box::pin(async { panic!("Oversized field executed") }));
    let result = Harness::with_tools(options(root.path(), provider), vec![tool])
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
    let result = Harness::with_tools(options(root.path(), provider), vec![tool])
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
    let mut config = options(root.path(), provider);
    config.max_turns = 60;
    let result = Harness::with_tools(config, vec![tool])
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
    let harness = Harness::with_tools(options(root.path(), provider), vec![tool]).unwrap();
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
    let harness =
        Arc::new(Harness::with_tools(options(root.path(), provider), vec![probe()]).unwrap());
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
    ) -> BoxFuture<'a, std::result::Result<Value, ApiError>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn deadline_cancels_an_inflight_model_request() {
    let root = tempfile::tempdir().unwrap();
    let mut config = options(root.path(), Arc::new(PendingProvider));
    config.max_run_ms = 40;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::with_tools(config, vec![probe()])
            .unwrap()
            .run("Inspect.", None),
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
    let mut config = options(root.path(), provider);
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, vec![tool])
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert!(!result.records[0].result.ok);
    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(&event.body, EventBody::Input(input) if input.instruction.contains("could not be attributed")))
            .count(),
        1
    );
}

#[tokio::test]
async fn resumed_request_budget_stops_before_selecting_or_executing() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::new(Vec::new());
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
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
    let result = Harness::with_tools(config, vec![probe()])
        .unwrap()
        .run("Continue.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited);
    assert_eq!(result.requests, 2);
    assert_eq!(provider.calls(), 0);
    assert!(result.records.is_empty());
}

#[tokio::test]
async fn default_text_generation_uses_structured_choices_without_grid_questions() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let answer = if state["generation"]["phase"] == "tokens" {
                    let criteria = question["criteria"].as_object().unwrap();
                    let label = if state["generation"]["draft"] == "Hello!" {
                        "END"
                    } else {
                        criteria
                            .iter()
                            .find(|(_, value)| value.as_str() == Some("\"Hello!\""))
                            .unwrap()
                            .0
                            .as_str()
                    };
                    choose(label, question)
                } else if state["generation"]["phase"] == "plan" {
                    let label = question["criteria"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .find(|(_, value)| value.as_str() == Some("\"Hello!\""))
                        .unwrap()
                        .0;
                    choose(label, question)
                } else {
                    standard_answer(state, question, "write_text")
                };
                (key.clone(), answer)
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let mut tool = text_tool();
    tool.handler = Arc::new(|args, _| {
        Box::pin(async move {
            assert_eq!(args["content"], "Hello!");
            Ok(ToolResult::ok("Wrote exact text."))
        })
    });
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    );
    config.max_turns = 2;
    let result = Harness::with_tools(config, vec![tool])
        .unwrap()
        .run("Write the literal `Hello!`.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert!(result.records[0].result.ok);
    assert!(provider.requests().iter().all(|(state, questions)| {
        state["generation"]["grid"].is_null()
            && questions
                .as_object()
                .unwrap()
                .keys()
                .all(|key| !key.starts_with("cell_"))
    }));
}

#[tokio::test]
async fn non_python_grid_content_is_generated_validated_and_reported() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let mut answers = serde_json::Map::new();
        let generation = &state["generation"];
        for (key, question) in questions.as_object().unwrap() {
            let answer = if question["type"] == "noul" {
                noul_answer(1.0)
            } else if let Some(cell) = key.strip_prefix("cell_") {
                let mut coordinates = cell.split('_').map(|value| value.parse::<usize>().unwrap());
                let index = coordinates.next().unwrap()
                    * generation["grid"]["columns"].as_u64().unwrap() as usize
                    + coordinates.next().unwrap();
                let value = "Hello!\n"
                    .chars()
                    .nth(index)
                    .map(String::from)
                    .unwrap_or_default();
                let symbol = generation["grid"]["alphabet"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|symbol| symbol["value"] == value)
                    .and_then(|symbol| symbol["key"].as_str())
                    .unwrap_or("END");
                choose(symbol, question)
            } else if generation["phase"] == "shape" {
                choose("cells_8", question)
            } else {
                standard_answer(state, question, "write_text")
            };
            answers.insert(key.clone(), answer);
        }
        Ok(response(Value::Object(answers)))
    }));
    let mut tool = text_tool();
    tool.handler = Arc::new(|args, _| {
        Box::pin(async move {
            assert_eq!(args["content"], "Hello!\n");
            Ok(ToolResult::ok("Wrote exact text."))
        })
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider);
    config.experimental_grid = true;
    config.max_turns = 2;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, vec![tool])
        .unwrap()
        .run("Write Hello!", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert!(
        result.records[0].result.ok,
        "{}",
        result.records[0].result.output
    );
    let events = events.lock().unwrap();
    let text: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::Text(text) => Some(text),
            _ => None,
        })
        .collect();
    assert!(text.iter().any(|text| {
        text.progress
            .grid
            .as_ref()
            .is_some_and(|grid| grid.total >= 8)
    }));
    assert!(text.iter().any(|text| text.done && text.bytes == 7));
}

#[tokio::test]
async fn blocked_summary_uses_text_generation_and_rejects_an_invalid_draft() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let question = &questions["selection"];
        let label = if state["generation"]["phase"] == "tokens" {
            question["criteria"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .as_str()
        } else {
            "blocked"
        };
        Ok(response(json!({"selection": choose(label, question)})))
    }));
    let mut config = options(root.path(), provider);
    config.max_turns = 1;
    config.max_generation_steps = 1;
    let result = Harness::with_tools(config, Vec::new())
        .unwrap()
        .run("Explain the blocker.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert!(result.records.is_empty());
    assert!(result.summary.contains("exhausted"));
    assert!(result.model_summary.is_none());
}

#[tokio::test]
async fn action_max_tokens_retries_once_with_smaller_context_and_shared_accounting() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
        if requests.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(max_tokens());
        }
        Ok(response(
            json!({"selection": standard_answer(state, &questions["selection"], "probe")}),
        ))
    }));
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    );
    config.max_turns = 1;
    let harness = Harness::with_tools(config, vec![probe()]).unwrap();
    harness
        .observe(ToolRecord {
            turn: 0,
            tool: "host".to_owned(),
            args: ToolArgs::new(),
            result: ToolResult::ok("observed ".repeat(900)),
            repair: None,
        })
        .unwrap();
    let result = harness.run("Inspect.", None).await.unwrap();
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert_eq!(result.requests, 2);
    assert_eq!(result.records.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let requests = provider.requests();
    assert!(
        serde_json::to_vec(&requests[1].0).unwrap().len()
            < serde_json::to_vec(&requests[0].0).unwrap().len()
    );
}

#[tokio::test]
async fn completion_max_tokens_retries_once_and_stops_on_repeated_failure() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&calls);
    let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
        if state["completionCheck"] == true && requests.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(max_tokens());
        }
        Ok(response(
            json!({"selection": choose(if state["completionCheck"] == true { "complete" } else { "finish" }, &questions["selection"])}),
        ))
    }));
    let result = Harness::with_tools(options(root.path(), provider), Vec::new())
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.requests, 3);
    assert!(result.records.is_empty());

    let repeated_calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&repeated_calls);
    let failing = ScriptedProvider::responder(Box::new(move |state, questions| {
        if state["completionCheck"] == true {
            observed.fetch_add(1, Ordering::SeqCst);
            return Err(ApiError::Status {
                status: 422,
                message: "max_tokens_exceeded: still over budget".to_owned(),
            });
        }
        Ok(response(
            json!({"selection": choose("finish", &questions["selection"])}),
        ))
    }));
    let result = Harness::with_tools(options(root.path(), failing), Vec::new())
        .unwrap()
        .run("Finish.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.summary.contains("still over budget"));
    assert_eq!(repeated_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn repeated_reads_and_failures_are_temporarily_unavailable() {
    let root = tempfile::tempdir().unwrap();
    for succeeds in [true, false] {
        let provider = ScriptedProvider::responder(Box::new(move |state, questions| {
            let question = &questions["selection"];
            let label = if state["completionCheck"] == true {
                "complete"
            } else if state["task"]["turn"] == 3 {
                assert!(question["criteria"].get("probe").is_none());
                assert!(
                    state["progressFeedback"]
                        .as_str()
                        .is_some_and(|feedback| !feedback.is_empty())
                );
                "finish"
            } else {
                "probe"
            };
            Ok(response(json!({"selection": choose(label, question)})))
        }));
        let mut tool = probe();
        tool.handler = Arc::new(move |_, _| {
            Box::pin(async move {
                Ok(if succeeds {
                    ToolResult::ok("Same observation")
                } else {
                    ToolResult::fail("Same failure")
                })
            })
        });
        let result = Harness::with_tools(options(root.path(), provider), vec![tool])
            .unwrap()
            .run("Inspect.", None)
            .await
            .unwrap();
        assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
        assert_eq!(result.records.len(), 2);
    }
}

#[tokio::test]
async fn consecutive_writes_to_the_same_path_require_observation_or_execution_next() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let mut answers = serde_json::Map::new();
        for (key, question) in questions.as_object().unwrap() {
            let label = if state["completionCheck"] == true {
                "complete"
            } else if state["generation"]["phase"] == "plan" {
                question["criteria"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .find(|(_, value)| value.as_str() == Some("\"same.txt\""))
                    .unwrap()
                    .0
                    .as_str()
            } else if state["task"]["turn"] == 3 {
                assert!(question["criteria"].get("write_file").is_none());
                assert!(question["criteria"].get("write_files").is_none());
                assert!(
                    state["progressFeedback"]
                        .as_str()
                        .unwrap()
                        .contains("same.txt")
                );
                "finish"
            } else {
                "write_file"
            };
            answers.insert(key.clone(), choose(label, question));
        }
        Ok(response(Value::Object(answers)))
    }));
    let mut write = probe();
    write.name = "write_file".to_owned();
    write.effect = ToolEffect::Write;
    write.fields = Fields::from_iter([(
        "path".to_owned(),
        Field {
            description: "Target path.".to_owned(),
            kind: FieldKind::String {
                max_bytes: Some(64),
                allow_empty: None,
            },
        },
    )]);
    let mut multi = probe();
    multi.name = "write_files".to_owned();
    multi.effect = ToolEffect::Write;
    let result = Harness::with_tools(options(root.path(), provider), vec![write, multi])
        .unwrap()
        .run("Write `same.txt`.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.records.len(), 2);
}

#[tokio::test]
async fn shell_output_events_are_ordered_between_start_and_end() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let label = if state["generation"]["phase"] == "plan" {
                    question["criteria"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .find(|(_, value)| {
                            value.as_str()
                                == Some(if state["generation"]["field"] == "cwd" {
                                    "\".\""
                                } else {
                                    "\"printf hi\""
                                })
                        })
                        .unwrap()
                        .0
                        .as_str()
                } else if state["field"] == "timeout_ms" {
                    question["criteria"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .find(|(_, value)| {
                            value.as_str().is_some_and(|value| value.contains("30000"))
                        })
                        .unwrap()
                        .0
                        .as_str()
                } else if state["generation"]["phase"] == "tokens" {
                    if state["generation"]["draft"] == "." {
                        "END"
                    } else {
                        question["criteria"]
                            .as_object()
                            .unwrap()
                            .iter()
                            .find(|(_, value)| value.as_str() == Some("\".\""))
                            .unwrap()
                            .0
                            .as_str()
                    }
                } else if state["completionCheck"] == true {
                    "complete"
                } else if state["task"]["turn"] == 1 {
                    "bash"
                } else {
                    "finish"
                };
                (key.clone(), choose(label, question))
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider);
    config.max_turns = 2;
    config.experimental_grid = true;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(
        config,
        built_in_tools()
            .into_iter()
            .filter(|tool| tool.name == "bash")
            .collect(),
    )
    .unwrap()
    .run("Run `printf hi`.", None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert!(result.records[0].result.ok);
    let events = events.lock().unwrap();
    let start = events
        .iter()
        .position(|event| matches!(event.body, EventBody::ToolStart(_)))
        .unwrap();
    let output = events
        .iter()
        .position(
            |event| matches!(&event.body, EventBody::ToolOutput(output) if output.text == "hi"),
        )
        .unwrap();
    let end = events
        .iter()
        .position(|event| matches!(event.body, EventBody::ToolEnd(_)))
        .unwrap();
    assert!(start < output && output < end);
}
