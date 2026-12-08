use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::tests::{choose, options, probe};
use super::*;
use crate::types::{ToolEffect, ToolResult};
use jev_sdk::testing::{ScriptedProvider, noul_answer, response};
use serde_json::{Value, json};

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

#[tokio::test]
async fn request_budget_covers_tool_request_checks_and_turn_timing() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|_, questions| {
        Ok(response(
            json!({"selection": choose("probe", &questions["selection"])}),
        ))
    }));
    let mut tool = probe();
    tool.handler = Arc::new(|_, context| {
        Box::pin(async move {
            context.assert_requests.as_ref().unwrap()(1)?;
            panic!("Tool ran beyond request budget")
        })
    });
    let mut config = options(root.path(), provider, vec![tool]);
    config.max_requests = 1;
    let result = Harness::new(config)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert_eq!(result.requests, 1);
    assert!(result.records.is_empty());
    assert_eq!(result.turn_timings.len(), 1);
    assert_eq!(result.turn_timings[0].requests, 1);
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
    let mut config = options(root.path(), provider, vec![shell_probe()]);
    config.verify = Some(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Verification {
                ok: false,
                reason: "Tests failed.".to_owned(),
            })
        })
    }));
    let result = Harness::new(config)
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
    let mut config = options(root.path(), finish_provider(), Vec::new());
    config.max_turns = 1;
    config.verify = Some(Arc::new(|_| {
        Box::pin(async { Err(Error::failed("verifier offline")) })
    }));
    let result = Harness::new(config)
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
    let controller = Arc::new(jev_sdk::AbortController::new());
    let abort = Arc::clone(&controller);
    let mut config = options(root.path(), finish_provider(), Vec::new());
    config.verify = Some(Arc::new(move |_| {
        abort.abort("Stop verifying.");
        Box::pin(std::future::pending())
    }));
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::new(config)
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
    let mut config = options(root.path(), finish_provider(), Vec::new());
    config.max_run_ms = 80;
    config.verify = Some(Arc::new(|_| Box::pin(std::future::pending())));
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        Harness::new(config).unwrap().run("Inspect.", None),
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
    let result = Harness::new(options(root.path(), provider, vec![shell_probe()]))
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
async fn completion_threshold_uses_probability_and_rejects_below_threshold() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answer = if state["completionCheck"] == true {
            noul_answer(0.9)
        } else {
            choose("finish", &questions["selection"])
        };
        let key = questions.as_object().unwrap().keys().next().unwrap();
        Ok(response(json!({key: answer})))
    }));
    let mut config = options(root.path(), provider, Vec::new());
    config.completion_threshold = Some(0.8);
    let result = Harness::new(config)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(result.requests, 2);

    let rejecting = ScriptedProvider::responder(Box::new(|state, questions| {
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
    let mut config = options(root.path(), rejecting, vec![shell_probe()]);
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
async fn long_legal_prompt_is_compacted_before_action_selection() {
    let root = tempfile::tempdir().unwrap();
    let provider = finish_provider();
    let result = Harness::new(options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        Vec::new(),
    ))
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
    let result = Harness::new(options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        vec![tool],
    ))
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
        let result = Harness::new(options(root.path(), provider, vec![tool]))
            .unwrap()
            .run("Inspect.", None)
            .await
            .unwrap();
        assert_eq!(result.status, RunStatus::Completed);
        assert_eq!(result.records.len(), 1);
        assert!(!result.records[0].result.ok);
    }
    let provider = ScriptedProvider::responder(Box::new(|_, _| {
        Err(jev_sdk::ApiError::Connection("offline".to_owned()))
    }));
    let result = Harness::new(options(root.path(), provider, vec![probe()]))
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
        Vec::new(),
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
    let result = Harness::new(config)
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
        Vec::new(),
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
    let result = Harness::new(config)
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
    let mut config = options(root.path(), finish_provider(), Vec::new());
    config.journal_directory = JournalDirectory::Default;
    config.on_event = Some(Arc::new(move |event| {
        observed
            .lock()
            .unwrap()
            .push(serde_json::to_value(event).unwrap());
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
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
    let harness = Harness::new(options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        vec![tool],
    ))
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
            .all(crate::run_context::RunContext::is_disposed)
    );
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
    let mut config = options(root.path(), finish_provider(), Vec::new());
    config.verify = Some(Arc::new(move |_| {
        observed.notify_one();
        Box::pin(std::future::pending())
    }));
    let harness = Harness::new(config).unwrap();
    let controller = jev_sdk::AbortController::new();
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
        vec![tool],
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
    let harness = Arc::new(Harness::new(config).unwrap());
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
fn invalid_limits_fields_and_duplicate_tools_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    let provider = finish_provider();
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        Vec::new(),
    );
    config.max_turns = 0;
    assert!(Harness::new(config).is_err());
    let mut config = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        Vec::new(),
    );
    config.completion_threshold = Some(f64::NAN);
    assert!(Harness::new(config).is_err());
    assert!(Harness::new(options(root.path(), provider, vec![probe(), probe()])).is_err());
}
