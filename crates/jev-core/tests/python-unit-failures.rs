#[path = "python-fixtures/mod.rs"]
mod fixture;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use jev_core::decisions::Decisions;
use jev_core::python_ast;
use jev_core::python_nodes::{name, node};
use jev_core::python_units;
use jev_core::run_context::{self, RunContext};
use jev_core::types::Error;
use jev_sdk::client::{ApiError, DecisionProvider};
use jev_sdk::signal::Signal;
use jev_sdk::testing::ScriptedProvider;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Barrier;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct UnitFixture {
    decomposition: Vec<Value>,
    bodies: Vec<Value>,
    main: Vec<Value>,
}

fn parts() -> Result<UnitFixture, serde_json::Error> {
    serde_json::from_str(include_str!("python-fixtures/unit-generation.json"))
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
    let error = python_ast::generate_python_ast(
        &decisions,
        &fixture::state(
            "Write Python helper functions greet(name) and shout(name), then print greet('greet').",
        ),
        "content",
        &fixture::options(),
    )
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
    let mut state = fixture::state(
        "Write Python helper functions greet(name) and shout(name), then print greet('greet').",
    );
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
async fn a_committed_repair_regenerates_its_caller_and_reuses_the_other_unit() -> TestResult {
    let context = RunContext::new();
    let fixture = parts()?;
    let caller = vec![
        json!({"unit":"greet","slot":"function_body","answer":"return"}),
        json!({"unit":"greet","slot":"expression","answer":"call"}),
        json!({"unit":"greet","slot":"callee","answer":{"value":"shout"}}),
        json!({"unit":"greet","slot":"argument_0","answer":"name"}),
        json!({"unit":"greet","slot":"reference","answer":{"value":"name"}}),
    ];
    let provider = fixture::provider(
        fixture
            .decomposition
            .into_iter()
            .chain(caller.clone())
            .chain(
                fixture
                    .bodies
                    .into_iter()
                    .filter(|entry| entry["unit"] == "shout"),
            )
            .chain(fixture.main)
            .collect(),
    );
    let decisions = fixture::decisions(provider, &context);
    let state = fixture::state(
        "Write Python helper functions greet(name) and shout(name), then print greet('greet').",
    );
    let source =
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options()).await?;
    let units: Vec<_> = context
        .units("content")?
        .ok_or("Missing cache")?
        .units
        .iter()
        .map(python_units::unit_from_cached)
        .collect();
    let repaired = units
        .iter()
        .find(|unit| unit.name == "shout")
        .ok_or("Missing shout")?;
    assert_eq!(
        python_units::commit_repaired_unit(&context, "content", repaired, &units)?,
        ["greet"]
    );
    let provider = fixture::provider(caller.into_iter().chain(parts()?.main).collect());
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    assert_eq!(
        python_ast::generate_python_ast(&decisions, &state, "content", &fixture::options()).await?,
        source
    );
    assert!(
        provider
            .requests()
            .iter()
            .any(|(state, _)| state["generation"]["unit"] == "greet")
    );
    assert!(
        provider
            .requests()
            .iter()
            .all(|(state, _)| state["generation"]["unit"] != "shout"
                && state["generation"]["slot"] != "unit_count")
    );
    context.dispose();
    Ok(())
}
