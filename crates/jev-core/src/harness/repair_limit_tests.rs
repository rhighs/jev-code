use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use jev_sdk::testing::{ScriptedProvider, choice_answer};
use serde_json::Value;

use super::repair_tests::{checking_shell, python_provider, task, tools};
use super::tests::options;
use super::*;
use crate::types::{EventBody, RepairKind, ToolResult};

struct RegenerationProvider {
    wrong: Arc<ScriptedProvider>,
    correct: Arc<ScriptedProvider>,
    repairing: Arc<AtomicBool>,
    reject: bool,
}

impl DecisionProvider for RegenerationProvider {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, std::result::Result<Value, jev_sdk::ApiError>> {
        Box::pin(async move {
            let generation = &state["generation"];
            if self.repairing.load(Ordering::SeqCst) && generation["phase"] == "ast" {
                if self.reject {
                    return Err(jev_sdk::ApiError::Status {
                        status: 503,
                        message: "repair model unavailable".to_owned(),
                        request_id: None,
                    });
                }
                return self.correct.decide(state, questions, signal).await;
            }
            let mut answer = self.wrong.decide(state, questions, signal).await?;
            if generation["phase"] == "ast" && generation["slot"] == "string" {
                for (key, question) in questions.as_object().unwrap() {
                    let criteria = question["criteria"].as_object().unwrap();
                    let wrong = criteria
                        .iter()
                        .find(|(_, value)| value.as_str() == Some("\"Wrong!\""))
                        .unwrap()
                        .0;
                    let correct = criteria
                        .iter()
                        .find(|(_, value)| value.as_str() == Some("\"Hello world!\""))
                        .unwrap()
                        .0;
                    let probabilities: Vec<_> = criteria
                        .keys()
                        .map(|label| {
                            (
                                label.as_str(),
                                if label == wrong {
                                    0.99
                                } else if label == correct {
                                    0.01
                                } else {
                                    0.0
                                },
                            )
                        })
                        .collect();
                    answer["answers"][key] = choice_answer(wrong, &probabilities);
                }
            }
            Ok(answer)
        })
    }
}

fn regeneration_setup(reject: bool) -> (Arc<dyn DecisionProvider>, Tool, Arc<AtomicUsize>) {
    let repairing = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut shell = checking_shell(Arc::clone(&calls), false);
    let handler = Arc::clone(&shell.handler);
    let after_shell = Arc::clone(&repairing);
    shell.handler = Arc::new(move |args, context| {
        let handler = Arc::clone(&handler);
        let after_shell = Arc::clone(&after_shell);
        Box::pin(async move {
            let result = handler(args, context).await?;
            after_shell.store(true, Ordering::SeqCst);
            Ok(result)
        })
    });
    (
        Arc::new(RegenerationProvider {
            wrong: python_provider(true, true),
            correct: python_provider(true, false),
            repairing,
            reject,
        }),
        shell,
        calls,
    )
}

#[tokio::test]
async fn non_near_tie_failure_regenerates_module_then_retries_successfully() {
    let root = tempfile::tempdir().unwrap();
    let (provider, shell, calls) = regeneration_setup(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider, tools(Some(shell)));
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let repaired = result.records.last().unwrap();
    assert!(repaired.result.ok);
    assert_eq!(
        repaired.repair.as_ref().unwrap().kind,
        RepairKind::ModuleRegeneration
    );
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Hello world!")
    );
    assert!(events.lock().unwrap().iter().any(|event| matches!(&event.body, EventBody::ToolEnd(record) if record.repair.as_ref().is_some_and(|repair| repair.kind == RepairKind::ModuleRegeneration && repair.cycle == Some(1)))));
}

#[tokio::test]
async fn repair_model_error_becomes_an_actionable_note_and_keeps_original_failure() {
    let root = tempfile::tempdir().unwrap();
    let (provider, shell, calls) = regeneration_setup(true);
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider, tools(Some(shell)));
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!result.records.last().unwrap().result.ok);
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Wrong!")
    );
    assert!(events.lock().unwrap().iter().any(|event| matches!(&event.body, EventBody::Input(input) if input.instruction.contains("Runtime repair for main.py failed") && input.instruction.contains("repair model unavailable") && input.instruction.contains("fix the failure directly"))));
}

#[tokio::test]
async fn shell_failure_stops_after_two_repair_cycles_and_three_executions() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(
        root.path(),
        python_provider(true, true),
        tools(Some(checking_shell(Arc::clone(&calls), true))),
    );
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(!result.records.last().unwrap().result.ok);
    assert_eq!(
        result
            .records
            .last()
            .unwrap()
            .repair
            .as_ref()
            .unwrap()
            .cycle,
        Some(2)
    );
    let events = events.lock().unwrap();
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::Input(input) if input.instruction.contains("Repair budget exhausted for main.py after 2 cycles"))));
    assert_eq!(events.iter().filter(|event| matches!(&event.body, EventBody::ToolStart(start) if start.tool == "write_file")).count(), 3);
}

#[tokio::test]
async fn failed_repair_write_restores_context_and_does_not_retry_shell() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&writes);
    let mut tools = tools(Some(checking_shell(Arc::clone(&calls), false)));
    let write = tools
        .iter_mut()
        .find(|tool| tool.name == "write_file")
        .unwrap();
    let handler = Arc::clone(&write.handler);
    write.handler = Arc::new(move |args, context| {
        let handler = Arc::clone(&handler);
        let observed = Arc::clone(&observed);
        Box::pin(async move {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                handler(args, context).await
            } else {
                Ok(ToolResult::fail("Disk write unavailable."))
            }
        })
    });
    let mut config = options(root.path(), python_provider(true, true), tools);
    config.max_turns = 3;
    let result = Harness::new(config)
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!result.records.last().unwrap().result.ok);
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Wrong!")
    );
}
