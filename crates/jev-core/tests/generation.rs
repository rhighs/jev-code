use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use jev_core::decisions::{Decisions, State};
use jev_core::generation::{
    GenerateOptions, TextUpdate, generate_arguments, generate_text, syntax_feedback,
};
use jev_core::run_context::RunContext;
use jev_core::testing::{self, ScriptedProvider};
use jev_core::text_plan;
use jev_core::types::{Decoder, Fields};
use jev_core::{ApiError, DecisionProvider, Signal};
use serde_json::{Map, Value, json};

fn decisions(provider: Arc<ScriptedProvider>) -> Decisions {
    Decisions::new(provider, 400, &Signal::never(), 4, RunContext::new(), None)
}

fn state(value: Value) -> State {
    value.as_object().cloned().unwrap_or_default()
}

fn options() -> GenerateOptions {
    GenerateOptions {
        max_steps: 128,
        max_bytes: 20_000,
        ..GenerateOptions::default()
    }
}

fn fields(value: Value) -> serde_json::Result<Fields> {
    serde_json::from_value(value)
}

fn answer(question: &Value, selected: &str) -> Value {
    let criteria = question["criteria"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    assert!(
        criteria.contains_key(selected),
        "Unavailable {selected}: {criteria:?}"
    );
    let probabilities = criteria
        .keys()
        .map(|key| (key.as_str(), f64::from(key == selected)))
        .collect::<Vec<_>>();
    testing::choice_answer(selected, &probabilities)
}

fn responder(
    select: impl Fn(&Value, &str, &Value) -> String + Send + Sync + 'static,
) -> Arc<ScriptedProvider> {
    ScriptedProvider::responder(Box::new(move |state, questions| {
        let answers = questions
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, question)| (key.clone(), answer(question, &select(state, key, question))))
            .collect::<Map<_, _>>();
        Ok(testing::response(Value::Object(answers)))
    }))
}

fn token_choice(input: &Value, question: &Value, target: &str) -> String {
    let draft = input["generation"]["draft"].as_str().unwrap_or_default();
    assert!(
        target.starts_with(draft),
        "Unexpected draft {draft:?} for {target:?}"
    );
    let rest = &target[draft.len()..];
    if rest.is_empty() {
        return "END".to_owned();
    }
    question["criteria"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let token = serde_json::from_str::<String>(value.as_str()?).ok()?;
            (!token.is_empty() && rest.starts_with(&token)).then_some((key, token.len()))
        })
        .max_by_key(|(_, length)| *length)
        .map(|(key, _)| key.clone())
        .unwrap_or_default()
}

fn text_provider(target: &'static str) -> Arc<ScriptedProvider> {
    responder(move |input, _, question| {
        if input["generation"]["phase"] == "plan" {
            "free".to_owned()
        } else {
            token_choice(input, question, target)
        }
    })
}

fn capture(mut options: GenerateOptions) -> (GenerateOptions, Arc<Mutex<Vec<TextUpdate>>>) {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&updates);
    options.on_text = Some(Arc::new(move |update| {
        captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(update);
        Box::pin(async { Ok(()) })
    }));
    (options, updates)
}

struct PendingProvider(Arc<AtomicUsize>);

impl DecisionProvider for PendingProvider {
    fn decide<'a>(
        &'a self,
        _: &'a Value,
        _: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            signal.cancelled().await;
            Err(ApiError::Connection("cancelled".to_owned()))
        })
    }
}

#[tokio::test]
async fn text_grids_run_concurrently_and_preserve_arbitrary_whitespace() {
    let provider = ScriptedProvider::responder(Box::new(|input, questions| {
        let generation = &input["generation"];
        let text = if generation["field"] == "path" {
            "sum.txt"
        } else {
            "export const value = 42;\n"
        };
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let value = if question["type"] == "noul" {
                    testing::noul_answer(1.0)
                } else {
                    let criteria = question["criteria"].as_object().unwrap();
                    let selected = if criteria.contains_key("free") {
                        "free".to_owned()
                    } else if let Some(cell) = key.strip_prefix("cell_") {
                        let mut cell = cell.split('_').map(|part| part.parse::<usize>().unwrap());
                        let columns =
                            usize::try_from(generation["grid"]["columns"].as_u64().unwrap())
                                .unwrap();
                        let index = cell.next().unwrap() * columns + cell.next().unwrap();
                        let character = text
                            .chars()
                            .nth(index)
                            .map(String::from)
                            .unwrap_or_default();
                        generation["grid"]["alphabet"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|symbol| symbol["value"] == character)
                            .unwrap()["key"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                    } else {
                        criteria
                            .keys()
                            .find(|key| *key == "cells_32")
                            .or_else(|| criteria.keys().next_back())
                            .unwrap()
                            .clone()
                    };
                    answer(question, &selected)
                };
                (key.clone(), value)
            })
            .collect::<Map<_, _>>();
        Ok(testing::response(Value::Object(answers)))
    }));
    let active = Arc::new(Mutex::new((BTreeSet::<String>::new(), false)));
    let captured = Arc::clone(&active);
    let options = GenerateOptions {
        experimental_grid: true,
        grid_batch_size: Some(8),
        concurrency: Some(4),
        on_text: Some(Arc::new(move |update| {
            let mut active = captured.lock().unwrap();
            active.0.insert(update.field.clone());
            active.1 |= active.0.len() > 1;
            if update.done {
                active.0.remove(&update.field);
            }
            Box::pin(async {
                tokio::task::yield_now().await;
                Ok(())
            })
        })),
        ..options()
    };
    let args = generate_arguments(
        &decisions(provider),
        &state(json!({"task":{"prompt":"Create sum.txt."},"action":"write_file"})),
        &fields(json!({"path":{"type":"string","description":"Path."},"content":{"type":"string","description":"Contents."}})).unwrap(),
        &options,
    )
    .await
    .unwrap();
    assert_eq!(
        json!(args),
        json!({"path":"sum.txt","content":"export const value = 42;\n"})
    );
    assert!(active.lock().unwrap().1);
    assert!(
        syntax_feedback(
            &state(json!({"argumentsSoFar":{"path":"sum.ts"}})),
            "content",
            args["content"].as_str().unwrap()
        )
        .is_empty()
    );
}

#[tokio::test]
async fn structured_text_preserves_empty_content_and_does_not_repeat_path_spans() {
    let mut options = options();
    options.allow_empty = true;
    assert_eq!(
        generate_text(
            &decisions(text_provider("")),
            &State::new(),
            "content",
            "Exact contents.",
            &options
        )
        .await
        .unwrap(),
        ""
    );
    options.allow_empty = false;
    let provider = text_provider("main.py");
    let actual = generate_text(
        &decisions(Arc::clone(&provider)),
        &state(json!({"task":{"prompt":"write a program that prints numbers from 1 to 10"},"action":"write_file"})),
        "path",
        "Destination file path.",
        &options,
    )
    .await
    .unwrap();
    assert_eq!(actual, "main.py");
    assert_eq!(
        provider.requests().last().unwrap().0["generation"]["draft"],
        "main.py"
    );
    assert!(
        !provider.requests().last().unwrap().1["selection"]["criteria"]
            .as_object()
            .unwrap()
            .values()
            .any(|value| *value == json!(json!("main.py").to_string()))
    );
}

#[tokio::test]
async fn whole_field_plans_use_workspace_files_and_publish_choice_progress() {
    for (input, chosen, expected, offered, excluded) in [
        (
            json!({"task":{"prompt":"write a program that prints numbers from 1 to 10"},"action":"write_file"}),
            "plan_1",
            "main.ts",
            "main.py",
            "absent",
        ),
        (
            json!({"task":{"prompt":"what happened exactly?"},"action":"read_file","workspace":{"files":["notes.md","main.ts"]}}),
            "plan_1",
            "main.ts",
            "notes.md",
            "main.py",
        ),
    ] {
        let provider = responder(move |_, _, _| chosen.to_owned());
        let (options, updates) = capture(options());
        let result = generate_text(
            &decisions(Arc::clone(&provider)),
            &state(input),
            "path",
            "File path.",
            &options,
        )
        .await
        .unwrap();
        assert_eq!(result, expected);
        let requests = provider.requests();
        let criteria = requests[0].1["selection"]["criteria"].as_object().unwrap();
        assert!(
            criteria
                .values()
                .any(|value| *value == json!(json!(offered).to_string()))
        );
        assert!(
            !criteria
                .values()
                .any(|value| *value == json!(json!(excluded).to_string()))
        );
        let updates = updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].done);
        assert_eq!(
            updates[0].progress.as_ref().unwrap().decoder,
            Decoder::Choice
        );
        assert_eq!(updates[0].progress.as_ref().unwrap().step, 1);
    }
}

#[tokio::test]
async fn commands_use_bash_ast_unless_grid_is_explicit() {
    let provider = responder(|input, _, _| {
        assert_eq!(input["generation"]["phase"], "bash_ast");
        "plan_0".to_owned()
    });
    let (options, updates) = capture(options());
    let source = generate_text(
        &decisions(provider),
        &state(json!({"task":{"prompt":"Run main.py."}})),
        "command",
        "Run it.",
        &options,
    )
    .await
    .unwrap();
    assert_eq!(source, "'python3' 'main.py'");
    assert_eq!(
        updates
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .progress
            .as_ref()
            .unwrap()
            .decoder,
        Decoder::Ast
    );
}

#[tokio::test]
async fn numeric_fields_offer_defaults_bounds_and_observed_values_and_validate_custom_text() {
    for selected in ["default", "number_-10", "number_42.25"] {
        let provider = responder(move |_, _, _| selected.to_owned());
        let args = generate_arguments(
            &decisions(provider),
            &state(json!({"task":{"prompt":"Use 42.25"}})),
            &fields(json!({"amount":{"type":"number","description":"Amount.","default":5,"min":-10,"max":50}})).unwrap(),
            &options(),
        )
        .await
        .unwrap();
        assert_eq!(
            args["amount"],
            match selected {
                "default" => json!(5),
                "number_-10" => json!(-10),
                _ => json!(42.25),
            }
        );
    }
    for (text, expected) in [
        ("3.75", None),
        ("-3.5", None),
        ("101", Some("outside its permitted range")),
        ("nan", Some("must be a number")),
        ("1e2", Some("must be a number")),
    ] {
        let provider = responder(move |input, _, question| {
            if input["generation"]["phase"] == "tokens" {
                token_choice(input, question, text)
            } else {
                "custom".to_owned()
            }
        });
        let result = generate_arguments(
            &decisions(provider),
            &State::new(),
            &fields(
                json!({"amount":{"type":"number","description":"Amount.","min":-100,"max":100}}),
            )
            .unwrap(),
            &options(),
        )
        .await;
        if let Some(message) = expected {
            assert!(result.unwrap_err().message().contains(message));
        } else {
            assert_eq!(result.unwrap()["amount"].as_f64(), text.parse::<f64>().ok());
        }
    }
}

#[tokio::test]
async fn over_budget_fields_fail_without_sending_requests() {
    let provider = ScriptedProvider::new(Vec::new());
    let error = generate_arguments(
        &decisions(Arc::clone(&provider)),
        &State::new(),
        &fields(json!({"limit":{"type":"number","description":"M".repeat(14_000),"default":1}}))
            .unwrap(),
        &options(),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .message()
            .starts_with("Field decision size failure: path=field, field=limit")
    );
    assert!(error.message().contains("cap=24000"));
    assert_eq!(provider.calls(), 0);
}

#[tokio::test]
async fn field_state_compaction_keeps_recent_records_inside_the_request_cap() {
    let recent = (0..8)
        .map(|index| json!({"turn":index+1,"tool":"bash","args":{"command":format!("run {index}"),"timeout_ms":""},"result":{"ok":true,"output":"o".repeat(4000)}}))
        .collect::<Vec<_>>();
    let input =
        state(json!({"task":{"prompt":"Probe the limit."},"action":"probe","recent":recent}));
    assert!(serde_json::to_vec(&input).unwrap().len() > 24_000);
    let provider = responder(|_, _, _| "default".to_owned());
    let args = generate_arguments(
        &decisions(Arc::clone(&provider)),
        &input,
        &fields(json!({"limit":{"type":"number","description":"Limit.","default":5}})).unwrap(),
        &options(),
    )
    .await
    .unwrap();
    assert_eq!(json!(args), json!({"limit":5}));
    let requests = provider.requests();
    assert_eq!(requests[0].0["recent"].as_array().unwrap().len(), 4);
    assert!(
        requests[0].0["recent"]
            .as_array()
            .unwrap()
            .iter()
            .all(|record| record["result"]["output"].as_str().unwrap().len() <= 820)
    );
}

#[tokio::test]
async fn over_budget_text_plans_skip_requests_and_emit_a_note() {
    let provider = ScriptedProvider::new(Vec::new());
    let decisions = decisions(Arc::clone(&provider));
    let notes = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&notes);
    let options = GenerateOptions {
        note: Some(Arc::new(move |note| {
            captured.lock().unwrap().push(note);
            Box::pin(async { Ok(()) })
        })),
        ..options()
    };
    let prompt = format!(
        "Write a Python program that prints {}",
        (0..120)
            .map(|index| format!("\"literal_{index}_{}\"", "l".repeat(200)))
            .collect::<Vec<_>>()
            .join(" ")
    );
    assert!(
        text_plan::plan_text(
            &decisions,
            &state(json!({"task":{"prompt":prompt}})),
            "content",
            &[],
            options.note.as_ref()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(provider.calls(), 0);
    assert!(!notes.lock().unwrap().is_empty());
    assert!(notes.lock().unwrap().iter().all(|note| {
        note.contains("was skipped (size failure): path=plan,") && note.contains("cap=24000")
    }));
}

#[tokio::test]
async fn field_failures_cancel_siblings_without_cancelling_the_parent_decisions() {
    let started = Arc::new(AtomicUsize::new(0));
    let decisions = Decisions::new(
        Arc::new(PendingProvider(Arc::clone(&started))),
        400,
        &Signal::never(),
        4,
        RunContext::new(),
        None,
    );
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        generate_arguments(
            &decisions,
            &state(json!({"task":{"prompt":"Write plain text."}})),
            &fields(json!({
                "content":{"type":"string","description":"Contents."},
                "limit":{"type":"number","description":"F".repeat(14_000),"default":1}
            }))
            .unwrap(),
            &options(),
        ),
    )
    .await
    .unwrap();
    assert!(
        result
            .unwrap_err()
            .message()
            .starts_with("Field decision size failure")
    );
    assert!(decisions.throw_if_aborted().is_ok());
}

#[tokio::test]
async fn dispatch_routes_and_validates_every_available_bundled_language() {
    let context = RunContext::new();
    let python_provider = responder(|input, key, question| {
        let generation = &input["generation"];
        let slot = generation["slot"].as_str().unwrap_or(key);
        let criteria = question["criteria"].as_object().unwrap();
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
            "string" => criteria
                .iter()
                .find(|(_, value)| value.as_str() == Some("\"Hello, world!\""))
                .unwrap()
                .0
                .clone(),
            slot => panic!("Unexpected Python slot {slot}"),
        }
    });
    let (python_options, python_updates) = capture(GenerateOptions {
        context: Some(context.clone()),
        ..options()
    });
    let python_input = state(
        json!({"task":{"prompt":"Create a simple Python hello world."}, "argumentsSoFar":{"path":"main.py"}}),
    );
    let python_source = generate_text(
        &Decisions::new(
            python_provider,
            400,
            &Signal::never(),
            4,
            context.clone(),
            None,
        ),
        &python_input,
        "content",
        "Python source.",
        &python_options,
    )
    .await
    .unwrap();
    assert_eq!(python_source, "print('Hello, world!')\n");
    assert_eq!(
        python_updates
            .lock()
            .unwrap()
            .iter()
            .filter(|update| update.done)
            .count(),
        1
    );
    context.dispose();
    for dialect in jev_core::lang::bundled_dialects() {
        let tool = match dialect.id {
            "c" => Some(("cc", "--version")),
            "rust" => Some(("rustc", "--version")),
            "go" => Some(("go", "version")),
            "lua" => Some(("lua", "-v")),
            "ruby" => Some(("ruby", "--version")),
            _ => None,
        };
        if tool.is_some_and(|(program, argument)| {
            !std::process::Command::new(program)
                .arg(argument)
                .output()
                .is_ok_and(|output| output.status.success())
        }) {
            continue;
        }
        let provider =
            responder(
                |input, _, question| match input["generation"]["slot"].as_str().unwrap() {
                    "module_body" => if question["criteria"].get("finish").is_some() {
                        "finish"
                    } else {
                        "print"
                    }
                    .to_owned(),
                    "printed" => "string".to_owned(),
                    "string" => question["criteria"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .find(|(_, value)| *value == "\"hello\"")
                        .unwrap()
                        .0
                        .clone(),
                    slot => panic!("Unexpected slot {slot}"),
                },
            );
        let (options, updates) = capture(options());
        let input = state(
            json!({"task":{"prompt":"Print \"hello\"."}, "argumentsSoFar":{"path":format!("main{}",dialect.extensions[0])}}),
        );
        let source = generate_text(&decisions(provider), &input, "content", "Source.", &options)
            .await
            .unwrap();
        assert!(source.contains("hello"), "{}: {source}", dialect.id);
        assert_eq!(
            updates
                .lock()
                .unwrap()
                .iter()
                .filter(|update| update.done)
                .count(),
            1
        );
    }
}
