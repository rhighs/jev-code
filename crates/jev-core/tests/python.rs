#[path = "python-fixtures/mod.rs"]
mod fixture;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use jev_core::decisions::{Decisions, State};
use jev_core::generation::TextUpdate;
use jev_core::python_ast;
use jev_core::python_nodes::{name, node};
use jev_core::python_units;
use jev_core::run_context::{self, DecisionKind, RunContext};
use jev_core::testing::ScriptedProvider;
use jev_core::types::{Decoder, RepairKind};
use jev_core::{ApiError, DecisionProvider, Error, Signal};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Barrier;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct Case {
    name: String,
    prompt: String,
    source: Option<String>,
    script: Vec<Value>,
}

#[derive(Deserialize)]
struct UnitFixture {
    decomposition: Vec<Value>,
    bodies: Vec<Value>,
    main: Vec<Value>,
}

fn parts() -> Result<UnitFixture, serde_json::Error> {
    serde_json::from_str(include_str!("python-fixtures/unit-generation.json"))
}

fn unit_script() -> Result<Vec<Value>, serde_json::Error> {
    let fixture = parts()?;
    Ok(fixture
        .decomposition
        .into_iter()
        .chain(fixture.bodies)
        .chain(fixture.main)
        .collect())
}

fn unit_prompt() -> State {
    fixture::state(
        "Write Python helper functions greet(name) and shout(name), then print greet('greet').",
    )
}

fn requests(provider: &ScriptedProvider) -> Vec<(String, Value, Value)> {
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

struct ParallelProvider {
    inner: Arc<ScriptedProvider>,
    gate: Barrier,
    seen: Mutex<HashSet<String>>,
    pending: AtomicUsize,
    maximum: AtomicUsize,
}

impl DecisionProvider for ParallelProvider {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(async move {
            let unit = state["generation"]["unit"].as_str();
            let first = unit.is_some_and(|unit| {
                self.seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(unit.to_owned())
            });
            if first {
                let pending = self.pending.fetch_add(1, Ordering::SeqCst) + 1;
                self.maximum.fetch_max(pending, Ordering::SeqCst);
                self.gate.wait().await;
            }
            let result = self.inner.decide(state, questions, signal).await;
            if first {
                self.pending.fetch_sub(1, Ordering::SeqCst);
            }
            result
        })
    }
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
        if case.name == "an else branch renders" {
            assert!(seen.iter().any(|(slot, state, _)| {
                slot == "else_body"
                    && state["partialSource"]
                        .as_str()
                        .is_some_and(|source| source.contains("else:\n    __jev_pending__"))
            }));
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
        for piece in &pieces {
            script.push(json!({"answer":{"value":serde_json::to_string(piece)?}, "once":true}));
        }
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

#[tokio::test]
async fn module_repair_substitutes_one_leaf_without_provider_requests() -> TestResult {
    let context = RunContext::new();
    let provider = fixture::provider(vec![
        json!({"slot":"unit_count", "answer":"0"}),
        json!({"slot":"module_body", "answer":"expr", "once":true}),
        json!({"slot":"expression", "answer":"call"}),
        json!({"slot":"callee", "answer":{"value":"print"}}),
        json!({"slot":"argument_count", "answer":"1"}),
        json!({"slot":"argument_0", "answer":"binary"}),
        json!({"slot":"operator", "answer":"Div"}),
        json!({"slot":"left", "answer":"number"}),
        json!({"slot":"number", "answer":{"value":1}, "once":true}),
        json!({"slot":"right", "answer":"number"}),
        json!({"slot":"number", "answer":{"value":0}, "runnerUp":{"value":1}}),
        json!({"slot":"module_body", "answer":"finish"}),
    ]);
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    let source = python_ast::generate_python_ast(
        &decisions,
        &fixture::state("Print a division result."),
        "content",
        &fixture::options(),
    )
    .await?;
    assert_eq!(source, "print(1 / 0)\n");
    context.adopt_written_file("content", "main.py")?;
    let attribution = python_units::attribute_failure(
        &context,
        "Traceback (most recent call last):\n  File \"/ws/main.py\", line 1, in <module>\n    print(1 / 0)\nZeroDivisionError: division by zero",
        "/ws",
    )?
    .ok_or("Missing repair attribution")?;
    let scope = run_context::attempt_scope("main.py", None, None, None);
    let path = context.path_for(&scope)?;
    assert_eq!(
        path.iter()
            .filter(|entry| entry.question_key == "module_body")
            .count(),
        2,
        "{path:#?}"
    );
    let before = provider.calls();
    let repaired =
        python_ast::repair_python_failure(&decisions, &context, &attribution, &fixture::options())
            .await?
            .ok_or("Missing repair result")?;
    assert_eq!(repaired.outcome.kind, RepairKind::ModuleSubstitution);
    assert_eq!(repaired.files["main.py"], "print(1 / 1)\n");
    assert_eq!(provider.calls(), before);
    let decision_id = attribution.decision_id.ok_or("Missing decision id")?;
    let updated = context.path_for(&scope)?;
    assert_eq!(
        updated
            .iter()
            .find(|entry| entry.decision_id == decision_id)
            .ok_or("Missing updated entry")?
            .chosen,
        repaired.outcome.forced.ok_or("Missing forced label")?
    );
    Ok(())
}

#[tokio::test]
async fn six_units_overlap_without_exceeding_four_requests() -> TestResult {
    let context = RunContext::new();
    let mut script = vec![json!({"slot":"unit_count","answer":"6"})];
    let names = ["a", "b", "c", "d", "e", "f"];
    for (index, name) in names.iter().enumerate() {
        script.extend([
            json!({"slot":format!("unit_{index}_name"),"answer":{"value":name}}),
            json!({"slot":format!("unit_{index}_arity"),"answer":"0"}),
            json!({"slot":format!("unit_{index}_purpose"),"answer":{"value":"helper"}}),
            json!({"unit":name,"slot":"function_body","answer":"pass","once":true}),
            json!({"unit":name,"slot":"function_body","answer":"finish"}),
        ]);
    }
    script.push(json!({"slot":"module_body","answer":"finish"}));
    let provider = Arc::new(ParallelProvider {
        inner: fixture::provider(script),
        gate: Barrier::new(2),
        seen: Mutex::new(HashSet::new()),
        pending: AtomicUsize::new(0),
        maximum: AtomicUsize::new(0),
    });
    let handle = Arc::clone(&provider);
    let decisions = Decisions::new(handle, 200, &Signal::never(), 4, context.clone(), None);
    let source = python_ast::generate_python_ast(
        &decisions,
        &fixture::state("Python helper functions a b c d e f."),
        "content",
        &fixture::options(),
    )
    .await?;
    assert_eq!(
        source
            .lines()
            .filter(|line| line.starts_with("def "))
            .count(),
        6
    );
    assert!((2..=4).contains(&provider.maximum.load(Ordering::SeqCst)));
    assert_eq!(provider.pending.load(Ordering::SeqCst), 0);
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn static_return_repair_narrows_the_retry_and_shares_the_request_budget() -> TestResult {
    let mut script = vec![
        json!({"slot":"unit_count","answer":"1"}),
        json!({"slot":"unit_0_name","answer":{"value":"get_greeting"}}),
        json!({"slot":"unit_0_arity","answer":"1"}),
        json!({"slot":"unit_0_purpose","answer":{"value":"returns the greeting"}}),
        json!({"slot":"unit_0_parameter_0","answer":{"value":"name"}}),
        json!({"unit":"get_greeting","slot":"function_body","answer":"pass","once":true}),
        json!({"unit":"get_greeting","slot":"function_body","answer":"finish","once":true}),
        json!({"unit":"get_greeting","slot":"expression","answer":"string"}),
        json!({"unit":"get_greeting","slot":"string","answer":{"value":"greeting"}}),
        json!({"slot":"module_body","answer":"expr","once":true}),
        json!({"slot":"expression","answer":"call"}),
        json!({"slot":"callee","answer":{"value":"print"}}),
        json!({"slot":"argument_count","answer":"1"}),
        json!({"slot":"argument_0","answer":"string"}),
        json!({"slot":"string","answer":{"value":"greeting"}}),
        json!({"slot":"module_body","answer":"finish"}),
    ];
    let context = RunContext::new();
    let provider = fixture::provider(script.clone());
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    let state = fixture::state(
        "Write Python get_greeting(name) that returns the greeting, then print greeting.",
    );
    let source =
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options()).await?;
    assert_eq!(
        source,
        "def get_greeting(name):\n    return 'greeting'\nprint('greeting')\n"
    );
    let requests = provider.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|(state, _)| state["generation"]["unit"] == "get_greeting"
                && state["generation"]["slot"] == "function_body")
            .count(),
        2
    );
    assert!(requests.iter().any(
        |(state, _)| state["generation"]["repair"]["reason"] == "return"
            && state["generation"]["slot"] == "expression"
    ));
    let path = context.path_for(&run_context::attempt_scope(
        "content",
        Some("get_greeting"),
        None,
        None,
    ))?;
    assert!(
        path.iter()
            .all(|entry| entry.chosen != "pass" && entry.chosen != "finish")
    );
    context.dispose();
    let context = RunContext::new();
    script.retain(|entry| entry["unit"] != "get_greeting");
    script.extend([
        json!({"unit":"get_greeting","slot":"function_body","answer":"pass","once":true}),
        json!({"unit":"get_greeting","slot":"function_body","answer":"finish","once":true}),
    ]);
    let decisions = fixture::decisions(fixture::provider(script), &context);
    assert!(
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options())
            .await
            .is_err()
    );
    context.dispose();
    let fixture = parts()?;
    let provider = fixture::provider(
        fixture
            .decomposition
            .into_iter()
            .chain(fixture.bodies)
            .chain(fixture.main)
            .collect(),
    );
    let context = RunContext::new();
    let decisions = Decisions::new(provider, 12, &Signal::never(), 4, context.clone(), None);
    let error =
        python_ast::generate_python_ast(&decisions, &unit_prompt(), "content", &fixture::options())
            .await
            .err()
            .ok_or("Expected request limit")?;
    assert!(
        matches!(error, Error::Limit { .. } | Error::Exhausted { .. }),
        "{error}"
    );
    assert!(decisions.requests() <= 12);
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn a_failed_write_preserves_validated_units_and_rechecks_invalid_cached_bodies() -> TestResult
{
    let context = RunContext::new();
    let fixture = parts()?;
    let provider = fixture::provider(
        fixture
            .decomposition
            .into_iter()
            .chain(fixture.bodies)
            .collect(),
    );
    let decisions = fixture::decisions(provider, &context);
    let mut state = unit_prompt();
    state.insert("argumentsSoFar".to_owned(), json!({"path":"main.py"}));
    assert!(
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options())
            .await
            .is_err()
    );
    let mut cache = context.units("main.py")?.ok_or("Missing partial cache")?;
    assert!(cache.units.iter().all(|unit| unit.body.is_some()));
    let greet = cache
        .units
        .iter_mut()
        .find(|unit| unit.name == "greet")
        .ok_or("Missing greet")?;
    greet.body = Some(vec![node(
        "Return",
        json!({"value":name("missing", false)}),
    )]);
    context.set_units("main.py", Some(cache))?;
    let fixture = parts()?;
    let provider = fixture::provider(
        fixture
            .bodies
            .into_iter()
            .filter(|entry| entry["unit"] == "greet")
            .chain(fixture.main)
            .collect(),
    );
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    let source =
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options()).await?;
    assert!(source.contains("return 'greet'"));
    assert!(source.contains("def shout(name):\n    return name"));
    assert!(
        provider
            .requests()
            .iter()
            .all(|(state, _)| state["generation"]["slot"] != "unit_count"
                && state["generation"]["unit"] != "shout")
    );
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn unit_generation_batches_signatures_streams_the_module_and_reuses_cached_bodies()
-> TestResult {
    let context = RunContext::new();
    let provider = fixture::provider(unit_script()?);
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
    let source =
        python_ast::generate_python_ast(&decisions, &unit_prompt(), "content", &options).await?;
    assert_eq!(
        source,
        "def greet(name):\n    return 'greet'\n\ndef shout(name):\n    return name\nprint(greet('greet'))\n"
    );
    let root = context.path_for(&run_context::attempt_scope("content", None, None, None))?;
    assert_eq!(
        root.iter()
            .take(8)
            .map(|entry| entry.question_key.as_str())
            .collect::<Vec<_>>(),
        [
            "unit_count",
            "unit_0_name",
            "unit_0_arity",
            "unit_0_purpose",
            "unit_0_parameter_0",
            "unit_1_name",
            "unit_1_arity",
            "unit_1_purpose"
        ]
    );
    assert_eq!(
        root.iter()
            .take(4)
            .map(|entry| entry.kind)
            .collect::<Vec<_>>(),
        [
            DecisionKind::Structural,
            DecisionKind::Leaf,
            DecisionKind::Structural,
            DecisionKind::Leaf
        ]
    );
    let requests = provider.requests();
    let waves: Vec<Vec<&str>> = requests
        .iter()
        .filter_map(|(_, questions)| {
            let keys: Vec<&str> = questions.as_object()?.keys().map(String::as_str).collect();
            (keys.len() > 1).then_some(keys)
        })
        .collect();
    assert_eq!(
        waves,
        [
            vec!["unit_0_name", "unit_0_arity", "unit_0_purpose"],
            vec!["unit_1_name", "unit_1_arity", "unit_1_purpose"]
        ]
    );
    for unit in ["greet", "shout"] {
        let path = context.path_for(&run_context::attempt_scope(
            "content",
            Some(unit),
            None,
            None,
        ))?;
        assert!(!path.is_empty());
        assert!(
            path.iter()
                .all(|entry| entry.identity.unit.as_deref() == Some(unit))
        );
    }
    {
        let captured = updates.lock().unwrap_or_else(PoisonError::into_inner);
        let during: Vec<_> = captured
            .iter()
            .filter(|update| {
                update
                    .progress
                    .as_ref()
                    .and_then(|progress| progress.ast.as_ref())
                    .is_some_and(|ast| ast.unit.is_some())
            })
            .collect();
        assert!(during.len() >= 6);
        assert!(
            during
                .iter()
                .all(|update| update.value.contains("def greet(name):")
                    && update.value.contains("def shout(name):"))
        );
    }
    let cache = context.units("content")?.ok_or("Missing unit cache")?;
    assert!(cache.units.iter().all(|unit| unit.body.is_some()));
    assert_eq!(cache.units.len(), 2);
    context.adopt_written_file("content", "helpers.py")?;
    assert!(context.units("content")?.is_none());
    let next_provider = fixture::provider(parts()?.main);
    let next = fixture::decisions(Arc::clone(&next_provider), &context);
    let mut state = unit_prompt();
    state.insert("argumentsSoFar".to_owned(), json!({"path":"helpers.py"}));
    assert_eq!(
        python_ast::generate_python_ast(&next, &state, "content", &fixture::options()).await?,
        source
    );
    assert!(
        next_provider
            .requests()
            .iter()
            .all(|(state, _)| state["generation"].get("unit").is_none())
    );
    assert!(context.units("content")?.is_none());
    assert!(context.units("helpers.py")?.is_some());
    let changed = fixture::provider(unit_script()?);
    let next = fixture::decisions(Arc::clone(&changed), &context);
    let mut state = fixture::state("Now change greet(name) and shout(name) to new Python helpers.");
    state.insert("argumentsSoFar".to_owned(), json!({"path":"helpers.py"}));
    python_ast::generate_python_ast(&next, &state, "content", &fixture::options()).await?;
    assert!(
        changed
            .requests()
            .iter()
            .any(|(state, _)| state["generation"]["slot"] == "unit_count")
    );
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn search_scores_full_candidates_keeps_the_best_and_reuses_a_checked_body() -> TestResult {
    let context = RunContext::new();
    let fixture = parts()?;
    let mut script: Vec<_> = fixture
        .decomposition
        .into_iter()
        .filter(|entry| {
            !entry["slot"]
                .as_str()
                .unwrap_or_default()
                .starts_with("unit_1_")
        })
        .collect();
    script[0]["answer"] = json!("1");
    script.extend([
        json!({"unit":"greet","slot":"function_body","answer":"return"}),
        json!({"unit":"greet","slot":"expression","answer":"string"}),
        json!({"unit":"greet","slot":"string","candidate":0,"answer":{"value":"greet"}}),
        json!({"unit":"greet","slot":"string","candidate":1,"answer":{"value":"shout"}}),
        json!({"unit":"greet","slot":"candidate_score","candidate":0,"score":[0.0,0.0,1.0,0.0]}),
        json!({"unit":"greet","slot":"candidate_score","candidate":1,"score":[0.0,0.0,0.0,1.0]}),
    ]);
    script.extend(fixture.main);
    let provider = fixture::provider(script);
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    let updates = Arc::new(Mutex::new(Vec::<TextUpdate>::new()));
    let captured = Arc::clone(&updates);
    let mut options = fixture::options();
    options.search_width = Some(2);
    options.on_text = Some(Arc::new(move |update| {
        captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(update);
        Box::pin(async { Ok(()) })
    }));
    let source =
        python_ast::generate_python_ast(&decisions, &unit_prompt(), "content", &options).await?;
    assert_eq!(
        source,
        "def greet(name):\n    return 'shout'\nprint(greet('greet'))\n"
    );
    assert_eq!(context.kept_candidate("content", "greet")?, Some(1));
    assert_eq!(context.candidates_for("content", "greet")?.len(), 2);
    {
        let captured = updates.lock().unwrap_or_else(PoisonError::into_inner);
        let search: Vec<_> = captured
            .iter()
            .filter_map(|update| update.progress.as_ref())
            .filter(|progress| progress.decoder == Decoder::Search)
            .collect();
        assert_eq!(search.len(), 2);
        assert_eq!(
            search
                .last()
                .and_then(|progress| progress.ast.as_ref())
                .and_then(|ast| ast.kept),
            Some(true)
        );
    }
    let requests = provider.requests();
    let scoring: Vec<_> = requests
        .iter()
        .filter(|(state, _)| state["generation"]["phase"] == "search")
        .collect();
    assert_eq!(scoring.len(), 2);
    assert!(scoring.iter().all(|(state, _)| {
        state["generation"]["candidateSource"]
            .as_str()
            .is_some_and(|source| source.starts_with("def greet(name):"))
    }));
    context.adopt_written_file("content", "main.py")?;
    let attribution = python_units::attribute_failure(
        &context,
        "  File \"/ws/main.py\", line 2, in greet\n    return 'shout'\nTypeError: broken",
        "/ws",
    )?
    .ok_or("Missing attribution")?;
    let before = provider.calls();
    let repaired =
        python_ast::repair_python_failure(&decisions, &context, &attribution, &fixture::options())
            .await?
            .ok_or("Missing repair")?;
    assert_eq!(repaired.outcome.kind, RepairKind::CandidateReuse);
    assert!(repaired.files["main.py"].contains("return 'greet'"));
    assert_eq!(provider.calls(), before);
    assert_eq!(context.kept_candidate("main.py", "greet")?, Some(1));
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn project_generation_emits_a_valid_manifest_with_per_file_attribution() -> TestResult {
    let context = RunContext::new();
    let mut script = vec![
        json!({"slot":"package_name","answer":{"value":"helpers"}}),
        json!({"slot":"module_count","answer":"1"}),
        json!({"slot":"module_0_name","answer":{"value":"greeting"}}),
    ];
    let fixture = parts()?;
    script.extend(fixture.decomposition.into_iter().filter(|entry| {
        !entry["slot"]
            .as_str()
            .unwrap_or_default()
            .starts_with("unit_1_")
    }));
    script[3]["answer"] = json!("1");
    script.extend([
        json!({"slot":"unit_0_module","answer":"module_0"}),
        json!({"unit":"greet","slot":"function_body","answer":"return"}),
        json!({"unit":"greet","slot":"expression","answer":"string"}),
        json!({"unit":"greet","slot":"string","answer":{"value":"greet"},"runnerUp":{"value":"shout"}}),
    ]);
    script.extend(fixture.main);
    let provider = fixture::provider(script);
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
    let mut state = fixture::state(
        "Write a Python package helpers.greeting with greet(name) and shout; print greet.",
    );
    state.insert("argumentsSoFar".to_owned(), json!({"path":"project.json"}));
    let manifest =
        python_ast::generate_python_project(&decisions, &state, "content", &options).await?;
    let files = python_ast::parse_manifest(&manifest)?;
    assert_eq!(
        files.keys().map(String::as_str).collect::<Vec<_>>(),
        ["helpers/__init__.py", "helpers/greeting.py", "main.py"]
    );
    assert_eq!(
        files["main.py"],
        "from helpers.greeting import greet\nif __name__ == '__main__':\n    print(greet('greet'))\n"
    );
    assert_eq!(
        files["helpers/greeting.py"],
        "def greet(name):\n    return 'greet'\n"
    );
    assert_eq!(
        context
            .lines_for("helpers/greeting.py")?
            .ok_or("Missing line map")?[&2]
            .unit
            .as_deref(),
        Some("greet")
    );
    {
        let captured = updates.lock().unwrap_or_else(PoisonError::into_inner);
        let final_update = captured.last().ok_or("Missing project completion")?;
        assert!(final_update.done);
        assert_eq!(
            serde_json::from_str::<Value>(&final_update.value)?,
            serde_json::to_value(&files)?
        );
    }
    context.adopt_written_file("content", "project.json")?;
    let attribution = python_units::attribute_failure(
        &context,
        "  File \"/ws/helpers/greeting.py\", line 2, in greet\nTypeError: broken",
        "/ws",
    )?
    .ok_or("Missing project attribution")?;
    let before = provider.calls();
    let repaired =
        python_ast::repair_python_failure(&decisions, &context, &attribution, &fixture::options())
            .await?
            .ok_or("Missing project repair")?;
    assert_eq!(repaired.outcome.kind, RepairKind::UnitReplay);
    assert!(repaired.files["helpers/greeting.py"].contains("return 'shout'"));
    assert_eq!(provider.calls(), before);
    let mut cache = context
        .units("project.json")?
        .ok_or("Missing project cache")?;
    cache.units[0].module = Some("helpers.missing".to_owned());
    context.set_units("project.json", Some(cache))?;
    let next = fixture::decisions(fixture::provider(parts()?.main), &context);
    let error = python_ast::generate_python_project(&next, &state, "content", &fixture::options())
        .await
        .err()
        .ok_or("Expected unresolved project import")?;
    assert!(
        error
            .to_string()
            .contains("cannot resolve import helpers.missing"),
        "{error}"
    );
    assert!(
        context
            .units("project.json")?
            .ok_or("Missing invalidated cache")?
            .units
            .iter()
            .all(|unit| unit.body.is_none())
    );
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn repair_regenerates_confident_exhausted_and_structural_failures_but_skips_bad_alternatives()
-> TestResult {
    for mode in ["confident", "exhausted", "structural", "bad-alternative"] {
        let context = RunContext::new();
        let mut script = unit_script()?;
        if mode == "confident" {
            for entry in &mut script {
                if let Some(entry) = entry.as_object_mut() {
                    entry.remove("runnerUp");
                }
            }
        }
        if mode == "structural" {
            for entry in &mut script {
                if entry["unit"] == "greet" && entry["slot"] == "expression" {
                    entry["runnerUp"] = json!("name");
                }
            }
        }
        let provider = fixture::provider(script);
        let decisions = fixture::decisions(Arc::clone(&provider), &context);
        python_ast::generate_python_ast(&decisions, &unit_prompt(), "content", &fixture::options())
            .await?;
        context.adopt_written_file("content", "main.py")?;
        let mut attribution = python_units::attribute_failure(
            &context,
            "  File \"/ws/main.py\", line 2, in greet\n    return 'greet'\nTypeError: broken",
            "/ws",
        )?
        .ok_or("Missing attribution")?;
        if mode == "exhausted" {
            attribution.forced.clear();
        }
        if mode == "bad-alternative" {
            attribution.forced.insert(0, "not_a_label".to_owned());
        }
        if mode == "structural" {
            let path = context.path_for(&run_context::attempt_scope(
                "main.py",
                Some("greet"),
                None,
                None,
            ))?;
            let entry = path
                .iter()
                .find(|entry| entry.question_key == "expression")
                .ok_or("Missing structural decision")?;
            assert_ne!(entry.kind, DecisionKind::Leaf);
            attribution.decision_id = Some(entry.decision_id);
            attribution.forced = python_units::forced_labels(entry);
        }
        let before = provider.calls();
        let repaired = python_ast::repair_python_failure(
            &decisions,
            &context,
            &attribution,
            &fixture::options(),
        )
        .await?
        .ok_or("Missing repair")?;
        if mode == "bad-alternative" {
            assert_eq!(repaired.outcome.kind, RepairKind::UnitReplay);
            assert!(repaired.files["main.py"].contains("return 'shout'"));
            assert_eq!(provider.calls(), before);
            assert!(
                repaired
                    .outcome
                    .notes
                    .iter()
                    .any(|note| note.contains("no longer available"))
            );
        } else {
            assert_eq!(
                repaired.outcome.kind,
                RepairKind::UnitRegeneration,
                "{mode}"
            );
            assert!(repaired.files["main.py"].contains("return 'greet'"));
            assert!(provider.calls() > before);
        }
        context.dispose();
    }
    Ok(())
}
