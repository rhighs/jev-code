use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::tests::{choose, options, probe};
use super::{Harness, Verification};
use crate::client::{ApiError, DecisionProvider};
use crate::signal::Signal;
use crate::testing::{ScriptedProvider, choice_answer, response};
use crate::tools::built_in_tools;
use crate::types::{Decoder, EventBody, RepairKind, RunStatus, Tool, ToolEffect, ToolResult};

fn python_provider(with_shell: bool, wrong: bool) -> Arc<ScriptedProvider> {
    ScriptedProvider::responder(Box::new(move |state, questions| {
        let mut answers = serde_json::Map::new();
        for (key, question) in questions.as_object().unwrap() {
            let criteria = question["criteria"].as_object().unwrap();
            let generation = &state["generation"];
            let slot = generation["slot"].as_str().unwrap_or(key);
            let label = if state["completionCheck"] == true {
                "complete".to_owned()
            } else if generation["phase"] == "plan" {
                criteria
                    .iter()
                    .find(|(_, value)| value.as_str() == Some("\"main.py\""))
                    .unwrap()
                    .0
                    .clone()
            } else if generation["phase"] == "ast" {
                match slot {
                    "unit_count" => "0".to_owned(),
                    "module_body" => {
                        let source = generation["partialSource"].as_str().unwrap_or_default();
                        if source.contains("print(") && !source.contains("...") {
                            "finish"
                        } else {
                            "expr"
                        }
                        .to_owned()
                    }
                    "expression" => "call".to_owned(),
                    "callee" => criteria
                        .iter()
                        .find(|(_, value)| value.as_str() == Some("print"))
                        .unwrap()
                        .0
                        .clone(),
                    "argument_count" => "1".to_owned(),
                    "argument_0" => "string".to_owned(),
                    "string" => {
                        let literal = if wrong {
                            "\"Wrong!\""
                        } else {
                            "\"Hello world!\""
                        };
                        criteria
                            .iter()
                            .find(|(_, value)| value.as_str() == Some(literal))
                            .unwrap()
                            .0
                            .clone()
                    }
                    _ => panic!("Unhandled Python slot {slot}: {question}"),
                }
            } else if state["task"]["turn"] == 1 {
                "write_file".to_owned()
            } else if with_shell && state["task"]["turn"] == 2 {
                "shell".to_owned()
            } else {
                "finish".to_owned()
            };
            if wrong && generation["phase"] == "ast" && slot == "string" {
                let correct = criteria
                    .iter()
                    .find(|(_, value)| value.as_str() == Some("\"Hello world!\""))
                    .unwrap()
                    .0;
                let probabilities: Vec<_> = criteria
                    .keys()
                    .map(|candidate| {
                        (
                            candidate.as_str(),
                            if candidate == &label {
                                0.53
                            } else if candidate == correct {
                                0.47
                            } else {
                                0.0
                            },
                        )
                    })
                    .collect();
                answers.insert(key.clone(), choice_answer(&label, &probabilities));
            } else {
                assert!(
                    criteria.contains_key(&label),
                    "Unavailable {label} at {slot}: {question}"
                );
                answers.insert(key.clone(), choose(&label, question));
            }
        }
        Ok(response(Value::Object(answers)))
    }))
}

fn task() -> &'static str {
    "Create main.py in Python to print \"Hello world!\", not \"Wrong!\". Run it and verify its output."
}

fn checking_shell(calls: Arc<AtomicUsize>, always_fail: bool) -> Tool {
    Tool {
        name: "shell".to_owned(),
        description: "Run the generated Python program and check its actual output.".to_owned(),
        effect: ToolEffect::Shell,
        handler: Arc::new(move |_, context| {
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let output = tokio::process::Command::new("python3")
                    .arg("main.py")
                    .current_dir(&context.workspace)
                    .output()
                    .await?;
                let output = String::from_utf8_lossy(&output.stdout);
                Ok(if output.trim() == "Hello world!" && !always_fail {
                    ToolResult::ok("$ python3 main.py\nHello world!\n[exit 0]")
                } else {
                    ToolResult::fail(format!(
                        "Traceback (most recent call last):\n  File \"main.py\", line 1, in <module>\n    print({:?})\nAssertionError: expected \"Hello world!\", got {:?}",
                        output.trim(),
                        output.trim()
                    ))
                })
            })
        }),
        ..probe()
    }
}

fn tools(shell: Option<Tool>) -> Vec<Tool> {
    let mut tools: Vec<_> = built_in_tools()
        .into_iter()
        .filter(|tool| tool.name == "write_file")
        .collect();
    if let Some(shell) = shell {
        tools.push(shell);
    }
    tools
}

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
    ) -> BoxFuture<'a, std::result::Result<Value, ApiError>> {
        Box::pin(async move {
            let generation = &state["generation"];
            if self.repairing.load(Ordering::SeqCst) && generation["phase"] == "ast" {
                if self.reject {
                    return Err(ApiError::Status {
                        status: 503,
                        message: "repair model unavailable".to_owned(),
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
async fn generated_python_runs_then_finishes_with_factual_summary_and_ast_events() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), python_provider(true, false));
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(
        config,
        tools(Some(checking_shell(Arc::clone(&calls), false))),
    )
    .unwrap()
    .run(task(), None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(
        result
            .records
            .iter()
            .map(|record| record.tool.as_str())
            .collect::<Vec<_>>(),
        ["write_file", "shell"]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(result.summary.contains("Ran shell"));
    assert!(result.summary.contains("Hello world!"));
    assert!(result.model_summary.is_none());
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Hello world!")
    );
    let events = events.lock().unwrap();
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::Text(text) if text.progress.decoder == Decoder::Ast && text.progress.ast.as_ref().is_some_and(|ast| !ast.slot.is_empty()))));
    assert!(events.iter().any(|event| matches!(&event.body, EventBody::Text(text) if text.done && text.progress.decoder == Decoder::Ast)));
}

#[tokio::test]
async fn shell_failure_repairs_near_tie_leaf_writes_then_retries_with_fresh_approval() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let approved = Arc::clone(&approvals);
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    config.authorize = Some(Arc::new(move |tool, _, _| {
        approved.lock().unwrap().push(tool.name);
        Box::pin(async { Ok(true) })
    }));
    let result = Harness::with_tools(
        config,
        tools(Some(checking_shell(Arc::clone(&calls), false))),
    )
    .unwrap()
    .run(task(), None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *approvals.lock().unwrap(),
        ["write_file", "shell", "write_file", "shell"]
    );
    assert!(result.records.last().unwrap().result.ok);
    assert_eq!(
        result.records.last().unwrap().repair.as_ref().unwrap().kind,
        RepairKind::ModuleSubstitution
    );
    assert_eq!(result.records.len(), 2);
    let events = events.lock().unwrap();
    let records: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ToolEnd(record) => Some(record),
            _ => None,
        })
        .collect();
    assert_eq!(
        records
            .iter()
            .map(|record| record.tool.as_str())
            .collect::<Vec<_>>(),
        ["write_file", "shell", "write_file", "shell"]
    );
    assert!(!records[1].result.ok);
    assert!(records[2].result.ok);
    assert_eq!(
        records[2].repair.as_ref().unwrap().kind,
        RepairKind::ModuleSubstitution
    );
    assert!(records[3].result.ok);
    assert_eq!(records[3].repair.as_ref().unwrap().cycle, Some(1));
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Hello world!")
    );
}

#[tokio::test]
async fn declined_repair_restores_sources_line_maps_and_decision_choices() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::clone(&writes);
    let original = Arc::new(Mutex::new(None));
    let checked = Arc::clone(&original);
    let live = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&live);
    let mut shell = checking_shell(Arc::clone(&calls), false);
    let execute = Arc::clone(&shell.handler);
    shell.handler = Arc::new(move |args, context| {
        let checked = Arc::clone(&checked);
        *captured.lock().unwrap() = Some(context.run_context.clone());
        let execute = Arc::clone(&execute);
        Box::pin(async move {
            let snapshots = (
                context.run_context.source_for("main.py")?,
                context.run_context.lines_for("main.py")?,
                context.run_context.snapshot_run_state()?,
            );
            let previous = checked.lock().unwrap().clone();
            if let Some(previous) = previous {
                assert_eq!(snapshots, previous);
            } else {
                *checked.lock().unwrap() = Some(snapshots);
            }
            execute(args, context).await
        })
    });
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    config.verify = Some(Arc::new(move |_| {
        let context = live.lock().unwrap().clone().unwrap();
        let expected = original.lock().unwrap().clone().unwrap();
        Box::pin(async move {
            assert_eq!(context.source_for("main.py")?, expected.0);
            assert_eq!(context.lines_for("main.py")?, expected.1);
            assert_eq!(context.snapshot_run_state()?, expected.2);
            Ok(Verification {
                ok: true,
                reason: String::new(),
            })
        })
    }));
    config.authorize = Some(Arc::new(move |tool, _, _| {
        let allow = tool.name != "write_file" || approvals.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move { Ok(allow) })
    }));
    let result = Harness::with_tools(config, tools(Some(shell)))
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

#[tokio::test]
async fn declined_shell_retry_preserves_repaired_write_but_retains_original_failure() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::new(AtomicUsize::new(0));
    let shell_approvals = Arc::clone(&approvals);
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    config.authorize = Some(Arc::new(move |tool, _, _| {
        let allow = tool.name != "shell" || shell_approvals.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move { Ok(allow) })
    }));
    let result = Harness::with_tools(
        config,
        tools(Some(checking_shell(Arc::clone(&calls), false))),
    )
    .unwrap()
    .run(task(), None)
    .await
    .unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(approvals.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!result.records.last().unwrap().result.ok);
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Hello world!")
    );
}

#[tokio::test]
async fn verification_repairs_without_rejecting_completion_or_adding_a_failed_finish() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let mut config = options(root.path(), python_provider(false, true));
    config.max_turns = 2;
    config.verify = Some(Arc::new(move |workspace| {
        observed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let source = tokio::fs::read_to_string(workspace.join("main.py")).await?;
            Ok(Verification {
                ok: source.contains("Hello world!"),
                reason: "AssertionError: main.py printed Wrong!".to_owned(),
            })
        })
    }));
    let result = Harness::with_tools(config, tools(None))
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!result.records.iter().any(|record| record.tool == "finish"));
    assert!(
        std::fs::read_to_string(root.path().join("main.py"))
            .unwrap()
            .contains("Hello world!")
    );
}

#[tokio::test]
async fn edited_generated_source_is_not_overwritten_by_runtime_repair() {
    let root = tempfile::tempdir().unwrap();
    let mut shell = checking_shell(Arc::new(AtomicUsize::new(0)), false);
    shell.handler = Arc::new(|_, context| {
        Box::pin(async move {
            tokio::fs::write(
                context.workspace.join("main.py"),
                "print('user changed this')\n",
            )
            .await?;
            Ok(ToolResult::fail(
                "Traceback (most recent call last):\n  File \"main.py\", line 1\n    print('Wrong!')\nAssertionError: wrong output",
            ))
        })
    });
    let writes = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::clone(&writes);
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    config.authorize = Some(Arc::new(move |tool, _, _| {
        if tool.name == "write_file" {
            approvals.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async { Ok(true) })
    }));
    let result = Harness::with_tools(config, tools(Some(shell)))
        .unwrap()
        .run(task(), None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(root.path().join("main.py")).unwrap(),
        "print('user changed this')\n"
    );
}

#[tokio::test]
async fn non_near_tie_failure_regenerates_module_then_retries_successfully() {
    let root = tempfile::tempdir().unwrap();
    let (provider, shell, calls) = regeneration_setup(false);
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let mut config = options(root.path(), provider);
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, tools(Some(shell)))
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
    let mut config = options(root.path(), provider);
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(config, tools(Some(shell)))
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
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::with_tools(
        config,
        tools(Some(checking_shell(Arc::clone(&calls), true))),
    )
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
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(&event.body, EventBody::ToolStart(start) if start.tool == "write_file"))
            .count(),
        3
    );
}

#[tokio::test]
async fn failed_repair_write_restores_context_and_does_not_retry_shell() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&writes);
    let mut tool_list = tools(Some(checking_shell(Arc::clone(&calls), false)));
    let write = tool_list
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
    let mut config = options(root.path(), python_provider(true, true));
    config.max_turns = 3;
    let result = Harness::with_tools(config, tool_list)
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
