use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use jev_sdk::testing::{ScriptedProvider, choice_answer, response};
use serde_json::{Value, json};

use super::*;
use crate::types::{EventBody, Field, Fields, ToolEffect, ToolResult};

pub(super) fn choose(label: &str, question: &Value) -> Value {
    let probabilities: Vec<_> = question["criteria"]
        .as_object()
        .unwrap()
        .keys()
        .map(|key| (key.as_str(), f64::from(key == label)))
        .collect();
    choice_answer(label, &probabilities)
}

pub(super) fn options(
    root: &std::path::Path,
    provider: Arc<dyn DecisionProvider>,
    tools: Vec<Tool>,
) -> HarnessOptions {
    let mut options = HarnessOptions::new(root, provider);
    options.tools = Some(tools);
    options.journal_directory = JournalDirectory::Disabled;
    options
}

pub(super) fn probe() -> Tool {
    Tool {
        name: "probe".to_owned(),
        description: "Inspect the requested result.".to_owned(),
        fields: Fields::new(),
        effect: ToolEffect::Read,
        handler: Arc::new(|_, context| {
            Box::pin(async move {
                context.assert_requests.as_ref().unwrap()(0)?;
                assert!(!context.run_context.is_disposed());
                Ok(ToolResult::ok("Observed the result."))
            })
        }),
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
    let mut options = options(root.path(), provider, vec![probe()]);
    options.on_event = Some(Arc::new(move |event| {
        observed.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }));
    let result = Harness::new(options)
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
async fn choice_fields_are_generated_together_before_approval() {
    let root = tempfile::tempdir().unwrap();
    let provider = ScriptedProvider::responder(Box::new(|state, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let label = if state["completionCheck"] == true {
                    "complete"
                } else if key == "mode" {
                    "fast"
                } else if key == "flag" {
                    "true"
                } else if state["task"]["turn"] == 1 {
                    "custom"
                } else {
                    "finish"
                };
                (key.clone(), choose(label, question))
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let mut tool = probe();
    tool.name = "custom".to_owned();
    tool.fields = Fields::from_iter([
        (
            "mode".to_owned(),
            Field {
                description: "Select mode.".to_owned(),
                kind: FieldKind::Enum {
                    choices: IndexMap::from_iter([
                        ("fast".to_owned(), "Fast.".to_owned()),
                        ("slow".to_owned(), "Slow.".to_owned()),
                    ]),
                },
            },
        ),
        (
            "flag".to_owned(),
            Field {
                description: "Enable flag?".to_owned(),
                kind: FieldKind::Boolean,
            },
        ),
    ]);
    tool.handler = Arc::new(|args, _| {
        Box::pin(async move {
            assert_eq!(json!(args), json!({"mode": "fast", "flag": true}));
            Ok(ToolResult::ok("Custom tool ran."))
        })
    });
    let mut options = options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        vec![tool],
    );
    options.authorize = Some(Arc::new(|_, args, _| {
        Box::pin(async move {
            assert_eq!(json!(args), json!({"mode": "fast", "flag": true}));
            Ok(true)
        })
    }));
    let result = Harness::new(options)
        .unwrap()
        .run("Run the custom tool.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{}", result.summary);
    assert_eq!(
        provider
            .requests()
            .iter()
            .filter(
                |(_, questions)| questions.get("mode").is_some() && questions.get("flag").is_some()
            )
            .count(),
        1
    );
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
    let mut options = options(root.path(), provider, vec![tool]);
    options.max_turns = 1;
    options.authorize = Some(Arc::new(|_, _, _| Box::pin(async { Ok(false) })));
    options.on_event = Some(Arc::new(|event| {
        Box::pin(async move {
            assert!(!matches!(event.body, EventBody::ToolStart(_)));
            Ok(())
        })
    }));
    let result = Harness::new(options)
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
    let controller = jev_sdk::AbortController::new();
    controller.abort("Stop now.");
    let result = Harness::new(options(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
        vec![probe()],
    ))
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
    let provider = ScriptedProvider::repeating(response(
        json!({"selection": choice_answer("missing", &[("probe", 1.0)])}),
    ));
    let mut options = options(root.path(), provider, vec![probe()]);
    options.authorize = Some(Arc::new(|_, _, _| {
        Box::pin(async { panic!("Invalid route authorized") })
    }));
    let result = Harness::new(options)
        .unwrap()
        .run("Inspect.", None)
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Error);
    assert!(result.records.is_empty());
}
