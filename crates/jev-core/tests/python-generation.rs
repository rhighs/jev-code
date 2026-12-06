#[path = "python-fixtures/mod.rs"]
mod fixture;

use std::sync::{Arc, Mutex, PoisonError};

use jev_core::generation::TextUpdate;
use jev_core::python_ast;
use jev_core::run_context::{self, DecisionKind, RunContext};
use jev_core::types::Decoder;
use serde::Deserialize;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Case {
    name: String,
    prompt: String,
    source: Option<String>,
    script: Vec<Value>,
}

fn requests(provider: &jev_sdk::testing::ScriptedProvider) -> Vec<(String, Value, Value)> {
    provider
        .requests()
        .iter()
        .flat_map(|(state, questions)| {
            questions
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, question)| {
                    let slot = if key == "selection" {
                        state["generation"]["slot"].as_str().unwrap_or_default()
                    } else {
                        key
                    };
                    (
                        slot.to_owned(),
                        state["generation"].clone(),
                        question["criteria"].clone(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn full_generation_matches_python_ast_fixtures() -> TestResult {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("python-fixtures/ast-generation.json"))?;
    for case in cases {
        let context = RunContext::new();
        let provider = fixture::provider(case.script);
        let decisions = fixture::decisions(Arc::clone(&provider), &context);
        let updates = Arc::new(Mutex::new(Vec::<TextUpdate>::new()));
        let captured = Arc::clone(&updates);
        let mut options = fixture::options();
        options.on_text = Some(Arc::new(move |update| {
            captured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(update);
            Box::pin(async { Ok(()) })
        }));
        let source = python_ast::generate_python_ast(
            &decisions,
            &fixture::state(&case.prompt),
            "content",
            &options,
        )
        .await
        .map_err(|error| format!("{}: {error}", case.name))?;
        if let Some(expected) = &case.source {
            assert_eq!(&source, expected, "{}", case.name);
        }
        assert!(!source.is_empty(), "{}", case.name);
        assert!(source.ends_with('\n'));
        let seen = requests(&provider);
        assert!(seen.iter().all(|(_, state, _)| state["phase"] == "ast"));
        let updates = updates.lock().unwrap_or_else(PoisonError::into_inner);
        let last = updates.last().ok_or("Missing final update")?;
        assert!(last.done);
        assert_eq!(last.value, source);
        assert_eq!(
            last.progress.as_ref().and_then(|progress| progress.bytes),
            Some(u64::try_from(source.len())?)
        );
        assert!(
            updates
                .iter()
                .filter_map(|update| update.progress.as_ref())
                .all(|progress| progress.decoder == Decoder::Ast)
        );
        assert!(updates.iter().any(|update| !update.done));
        let path = context.path_for(&run_context::attempt_scope("content", None, None, None))?;
        assert!(
            path.windows(2)
                .all(|pair| pair[0].decision_id < pair[1].decision_id)
        );
        assert!(
            path.iter()
                .any(|entry| entry.kind == DecisionKind::Structural)
        );
        if case.name == "function parameters enter" {
            let body = seen
                .iter()
                .find(|(slot, _, _)| slot == "function_body")
                .ok_or("Missing function body")?;
            assert_eq!(body.1["constraints"]["inFunction"], true);
            assert!(body.1["symbols"].as_array().is_some_and(
                |symbols| symbols.contains(&json!("a")) && symbols.contains(&json!("b"))
            ));
            assert_eq!(
                seen.last().ok_or("Missing last decision")?.1["constraints"]["inFunction"],
                false
            );
        }
        if case.name == "nested functions reset" {
            let body = seen
                .iter()
                .find(|(slot, _, _)| slot == "function_body")
                .ok_or("Missing nested function")?;
            assert_eq!(body.1["constraints"]["inLoop"], false);
            assert!(body.2.get("break").is_none());
            assert!(source.contains("    def main():\n        pass\n    break"));
        }
        if case.name == "assignment RHS" {
            let number = seen
                .iter()
                .position(|(slot, _, _)| slot == "string")
                .ok_or("Missing RHS")?;
            assert!(
                !seen[number].1["symbols"]
                    .as_array()
                    .is_some_and(|symbols| symbols.contains(&json!("message")))
            );
            assert!(seen.iter().skip(number + 1).any(|(_, state, _)| {
                state["symbols"]
                    .as_array()
                    .is_some_and(|symbols| symbols.contains(&json!("message")))
            }));
        }
        if case.name == "member arguments narrow" {
            assert_eq!(
                seen.iter()
                    .filter(|(slot, _, _)| slot == "argument_count")
                    .count(),
                1
            );
            let member = seen
                .iter()
                .position(|(slot, _, _)| slot == "member")
                .ok_or("Missing member")?;
            for (_, _, criteria) in seen
                .iter()
                .skip(member + 1)
                .filter(|(slot, _, _)| slot.starts_with("argument_"))
            {
                assert!(criteria.get("number").is_some());
                assert!(criteria.get("string").is_none());
                assert!(criteria.get("boolean").is_none());
            }
        }
        if case.name == "a typed argument narrows" {
            let member = seen
                .iter()
                .position(|(slot, _, _)| slot == "member")
                .ok_or("Missing member")?;
            let callee = seen
                .iter()
                .skip(member + 1)
                .find(|(slot, _, _)| slot == "callee")
                .ok_or("Missing typed callee")?;
            let criteria = callee.2.as_object().ok_or("Missing callee criteria")?;
            assert!(criteria.contains_key("member"));
            assert!(criteria.values().any(|value| *value == "len"));
            assert!(!criteria.values().any(|value| {
                ["range", "print", "str", "input"]
                    .iter()
                    .any(|name| value == name)
            }));
        }
        if case.name == "a multi-arity member" {
            let counts: Vec<&Value> = seen
                .iter()
                .filter(|(slot, _, _)| slot == "argument_count")
                .map(|(_, _, criteria)| criteria)
                .collect();
            assert_eq!(counts.len(), 2);
            assert_eq!(
                counts[1]
                    .as_object()
                    .ok_or("Missing counts")?
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["1", "2", "3"]
            );
        }
        if case.name == "a call on an unknown receiver" {
            assert!(seen.iter().any(|(slot, _, _)| slot == "method_name"));
            assert!(!seen.iter().any(|(slot, _, _)| slot == "member"));
        }
        if case.name == "an else branch renders" {
            assert!(seen.iter().any(|(slot, state, _)| {
                slot == "else_body"
                    && state["partialSource"]
                        .as_str()
                        .is_some_and(|source| source.contains("else:\n    __jev_pending__"))
            }));
        }
        if case.name == "lists are not offered" {
            assert!(
                seen.iter()
                    .filter(|(slot, _, _)| slot == "argument_0")
                    .all(|(_, _, criteria)| criteria.get("list").is_none())
            );
        }
        if case.name == "a call nested two levels" {
            let arguments: Vec<_> = seen
                .iter()
                .filter(|(slot, _, _)| slot == "argument_0")
                .collect();
            assert_eq!(arguments.len(), 2);
            assert!(arguments[0].2.get("call").is_some());
            assert!(arguments[1].2.get("call").is_none());
        }
        if case.name == "sibling call arguments batch" {
            let requests = provider.requests();
            let waves: Vec<Vec<&str>> = requests
                .iter()
                .map(|(_, questions)| {
                    questions
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, _)| key.as_str())
                        .collect()
                })
                .collect();
            assert!(
                waves
                    .iter()
                    .any(|keys| *keys == ["argument_0", "argument_1"])
            );
            let siblings: Vec<_> = path
                .iter()
                .filter(|entry| {
                    matches!(entry.question_key.as_str(), "argument_0" | "argument_1")
                        && entry.chosen == "number"
                })
                .collect();
            assert_eq!(siblings.len(), 2);
            assert!(
                siblings
                    .iter()
                    .all(|entry| entry.identity.field.as_deref() == Some("content")
                        && entry.kind == DecisionKind::Structural)
            );
        }
        if case.name == "blocks cannot repeat pass" {
            let blocks: Vec<_> = seen
                .iter()
                .filter(|(slot, _, _)| slot == "loop_body")
                .collect();
            assert_eq!(blocks.len(), 2);
            assert!(blocks[1].2.get("pass").is_none());
        }
        if case.name == "blocks stop at sixteen statements" {
            assert_eq!(source.lines().count(), 16);
            assert_eq!(
                seen.iter()
                    .filter(|(slot, _, _)| slot == "module_body")
                    .count(),
                16
            );
        }
        if case.name == "binary and compare children batch"
            || case.name == "comparison children batch"
        {
            assert!(provider.requests().iter().any(|(_, questions)| {
                questions.as_object().is_some_and(|questions| {
                    questions.keys().map(String::as_str).collect::<Vec<_>>() == ["left", "right"]
                })
            }));
        }
        context.dispose();
    }
    Ok(())
}

#[tokio::test]
async fn empty_byte_and_step_limits_do_not_complete_partial_source() -> TestResult {
    for (script, max_steps, max_bytes, message) in [
        (
            vec![
                json!({"answer":"0", "once":true}),
                json!({"answer":"finish", "once":true}),
            ],
            200,
            8000,
            "Unavailable finish",
        ),
        (
            vec![
                json!({"answer":"0", "once":true}),
                json!({"answer":"expr", "once":true}),
                json!({"answer":"call", "once":true}),
            ],
            1,
            8000,
            "budget",
        ),
        (
            vec![
                json!({"answer":"0", "once":true}),
                json!({"answer":"expr", "once":true}),
                json!({"answer":"call", "once":true}),
                json!({"answer":{"value":"print"}, "once":true}),
                json!({"answer":"1", "once":true}),
                json!({"answer":"string", "once":true}),
                json!({"answer":{"value":"Hello, world!"}, "once":true}),
                json!({"answer":"finish", "once":true}),
            ],
            200,
            5,
            "byte budget",
        ),
    ] {
        let context = RunContext::new();
        let provider = fixture::provider(script);
        let decisions = fixture::decisions(provider, &context);
        let mut options = fixture::options();
        options.max_steps = max_steps;
        options.max_bytes = max_bytes;
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&updates);
        options.on_text = Some(Arc::new(move |update| {
            captured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(update);
            Box::pin(async { Ok(()) })
        }));
        let error = python_ast::generate_python_ast(
            &decisions,
            &fixture::state("Create a simple Python hello world."),
            "content",
            &options,
        )
        .await
        .err()
        .ok_or("Expected a generation failure")?;
        assert!(error.to_string().contains(message), "{error}");
        assert!(
            !updates
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|update| update.done)
        );
        context.dispose();
    }
    let context = RunContext::new();
    let provider = fixture::provider(vec![
        json!({"answer":"0", "once":true}),
        json!({"answer":"finish", "once":true}),
    ]);
    let decisions = fixture::decisions(provider, &context);
    let mut options = fixture::options();
    options.allow_empty = true;
    assert_eq!(
        python_ast::generate_python_ast(
            &decisions,
            &fixture::state("Python empty module"),
            "content",
            &options
        )
        .await?,
        ""
    );
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn custom_spelling_stops_after_three_repeats_and_at_the_piece_cap() -> TestResult {
    for (pieces, succeeds) in [
        (vec!["split".to_owned(); 3], true),
        (
            (b'a'..=b'z')
                .chain(b'A'..=b'F')
                .map(|byte| char::from(byte).to_string())
                .collect(),
            false,
        ),
    ] {
        let mut script: Vec<Value> = vec!["0", "expr", "call", "print", "1", "string", "custom"]
            .into_iter()
            .map(|answer| json!({"answer":answer, "once":true}))
            .collect();
        script[3]["answer"] = json!({"value":"print"});
        script.extend(pieces.iter().map(|piece| json!({"answer":{"value":serde_json::to_string(piece).unwrap_or_default()}, "once":true})));
        if succeeds {
            script.push(json!({"answer":"finish", "once":true}));
        }
        let context = RunContext::new();
        let provider = fixture::provider(script);
        let decisions = fixture::decisions(Arc::clone(&provider), &context);
        let generated = python_ast::generate_python_ast(
            &decisions,
            &fixture::state("Print the words banana split."),
            "content",
            &fixture::options(),
        )
        .await;
        if succeeds {
            assert_eq!(generated?, "print('splitsplitsplit')\n");
        } else {
            assert!(
                generated
                    .err()
                    .ok_or("Expected piece limit")?
                    .to_string()
                    .contains("token budget")
            );
        }
        assert_eq!(
            requests(&provider)
                .iter()
                .filter(|(slot, _, _)| slot.starts_with("string_token:"))
                .count(),
            pieces.len()
        );
        context.dispose();
    }
    Ok(())
}
