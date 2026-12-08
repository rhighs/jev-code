use std::sync::atomic::{AtomicUsize, Ordering};

use super::tests::{choose, options, probe};
use super::*;
use crate::ast_adapters::AstAdapter;
use crate::tools::built_in_tools;
use crate::types::{
    AstProgress, Decoder, EventBody, Field, Fields, TextChange, TextProgress, ToolEffect,
    ToolResult,
};
use jev_sdk::testing::{ScriptedProvider, noul_answer, response};
use serde_json::{Value, json};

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

fn max_tokens() -> jev_sdk::ApiError {
    jev_sdk::ApiError::Status {
        status: 422,
        message: "max_tokens_exceeded".to_owned(),
        request_id: None,
    }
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
        vec![tool],
    );
    config.max_turns = 2;
    let result = Harness::new(config)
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
    let mut config = options(root.path(), provider, vec![tool]);
    config.experimental_grid = true;
    config.max_turns = 2;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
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
async fn malformed_batched_fields_fail_before_approval_or_execution() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let answer = if key == "flag" {
                    json!({"type": "boolean", "value": true})
                } else {
                    standard_answer(state, question, "probe")
                };
                (key.clone(), answer)
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let mut tool = probe();
    tool.fields = Fields::from_iter([(
        "flag".to_owned(),
        Field {
            description: "Enable?".to_owned(),
            kind: FieldKind::Boolean,
        },
    )]);
    tool.handler = Arc::new(|_, _| Box::pin(async { panic!("Malformed fields executed") }));
    let mut config = options(root.path(), provider, vec![tool]);
    config.authorize = Some(Arc::new(|_, _, _| {
        Box::pin(async { panic!("Malformed fields authorized") })
    }));
    let result = Harness::new(config)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.records.is_empty());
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
    let mut config = options(root.path(), provider, Vec::new());
    config.max_turns = 1;
    config.max_generation_steps = 1;
    let result = Harness::new(config)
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
        vec![probe()],
    );
    config.max_turns = 1;
    let harness = Harness::new(config).unwrap();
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
    let result = Harness::new(options(root.path(), provider, Vec::new()))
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
    let result = Harness::new(options(root.path(), failing, Vec::new()))
        .unwrap()
        .run("Finish.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.summary.contains("still over budget"));
    assert_eq!(repeated_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn registered_rust_adapter_receives_limits_and_emits_ast_text() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        Ok(response(Value::Object(
            questions
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, question)| {
                    (key.clone(), standard_answer(state, question, "write_text"))
                })
                .collect(),
        )))
    }));
    let mut tool = text_tool();
    tool.fields["content"].kind = FieldKind::String {
        max_bytes: Some(80),
        allow_empty: None,
    };
    tool.handler = Arc::new(|args, _| {
        Box::pin(async move {
            assert_eq!(args["content"], "node\n");
            Ok(ToolResult::ok("Generated mini AST."))
        })
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let adapter = AstAdapter {
        id: "mini".to_owned(),
        extensions: vec![".mini".to_owned()],
        languages: vec!["mini".to_owned()],
        validate: Arc::new(|source, _, _| {
            Box::pin(async move {
                assert_eq!(source, "node\n");
                Ok(())
            })
        }),
        project: None,
        generate: Arc::new(move |_, _, field, options| {
            let calls = Arc::clone(&observed);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(field, "content");
                assert_eq!(options.max_bytes, 80);
                let context = options.context.as_ref().unwrap();
                assert!(!context.is_disposed());
                if let Some(on_text) = &options.on_text {
                    on_text(crate::generation::TextUpdate {
                        field: field.to_owned(),
                        value: "node\n".to_owned(),
                        done: true,
                        change: Some(TextChange::Replace {
                            replace: "node\n".to_owned(),
                        }),
                        progress: Some(TextProgress {
                            decoder: Decoder::Ast,
                            step: 1,
                            cursor: crate::grid::grid_cursor("node\n"),
                            bytes: None,
                            grid: None,
                            ast: Some(AstProgress {
                                slot: "root".to_owned(),
                                production: "program".to_owned(),
                                ..AstProgress::default()
                            }),
                        }),
                    })
                    .await?;
                }
                Ok("node\n".to_owned())
            })
        }),
    };
    let mut config = options(root.path(), provider, vec![tool]);
    config.bundled_asts = false;
    config.max_turns = 2;
    let mut harness = Harness::new(config).unwrap();
    harness.register_ast(adapter.clone()).unwrap();
    assert!(harness.register_ast(adapter).is_err());
    let result = harness.run("Write mini syntax.", None).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(result.records[0].result.ok);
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
        let result = Harness::new(options(root.path(), provider, vec![tool]))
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
            } else if state["field"] == "path" {
                "same.txt"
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
            kind: FieldKind::Enum {
                choices: IndexMap::from_iter([
                    ("same.txt".to_owned(), "Same file".to_owned()),
                    ("other.txt".to_owned(), "Other file".to_owned()),
                ]),
            },
        },
    )]);
    let mut multi = probe();
    multi.name = "write_files".to_owned();
    multi.effect = ToolEffect::Write;
    let result = Harness::new(options(root.path(), provider, vec![write, multi]))
        .unwrap()
        .run("Write the file.", None)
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
    let mut config = options(
        root.path(),
        provider,
        built_in_tools()
            .into_iter()
            .filter(|tool| tool.name == "bash")
            .collect(),
    );
    config.max_turns = 2;
    config.experimental_grid = true;
    config.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(config)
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
