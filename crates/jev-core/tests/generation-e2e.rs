#[path = "python-fixtures/mod.rs"]
mod fixture;

use std::sync::{Arc, Mutex};

use jev_core::generation::{TextUpdate, generate_text};
use jev_core::python_ast;
use jev_core::run_context::RunContext;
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

#[derive(Deserialize)]
struct Units {
    decomposition: Vec<Value>,
    bodies: Vec<Value>,
    main: Vec<Value>,
}

fn assert_completion(updates: &[TextUpdate], value: &str) -> TestResult {
    assert!(updates.iter().any(|update| !update.done));
    assert_eq!(updates.iter().filter(|update| update.done).count(), 1);
    let last = updates.last().ok_or("Missing final update")?;
    assert!(last.done);
    assert_eq!(last.value, value);
    let progress = last.progress.as_ref().ok_or("Missing final progress")?;
    assert_eq!(progress.decoder, Decoder::Ast);
    assert_eq!(progress.bytes, Some(u64::try_from(value.len())?));
    Ok(())
}

#[tokio::test]
async fn dispatch_validates_every_existing_python_ast_generation_fixture() -> TestResult {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("python-fixtures/ast-generation.json"))?;
    for case in cases {
        let context = RunContext::new();
        let provider = fixture::provider(case.script);
        let decisions = fixture::decisions(provider, &context);
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&updates);
        let mut options = fixture::options();
        options.on_text = Some(Arc::new(move |update| {
            captured.lock().unwrap().push(update);
            Box::pin(async { Ok(()) })
        }));
        let mut state = fixture::state(&case.prompt);
        state.insert("argumentsSoFar".to_owned(), json!({"path":"main.py"}));
        let source = generate_text(&decisions, &state, "content", "Python source.", &options)
            .await
            .map_err(|error| format!("{}: {error}", case.name))?;
        if let Some(expected) = case.source {
            assert_eq!(source, expected, "{}", case.name);
        }
        assert!(!source.is_empty(), "{}", case.name);
        assert_completion(&updates.lock().unwrap(), &source)?;
        context.dispose();
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_generates_python_helper_units_and_retains_the_unit_cache() -> TestResult {
    let units: Units = serde_json::from_str(include_str!("python-fixtures/unit-generation.json"))?;
    let script = units
        .decomposition
        .into_iter()
        .chain(units.bodies)
        .chain(units.main)
        .collect();
    let context = RunContext::new();
    let decisions = fixture::decisions(fixture::provider(script), &context);
    let source = generate_text(
        &decisions,
        &fixture::state(
            "Write Python helper functions greet(name) and shout(name), then print greet('greet').",
        ),
        "content",
        "Python source.",
        &fixture::options(),
    )
    .await?;
    assert_eq!(
        source,
        "def greet(name):\n    return 'greet'\n\ndef shout(name):\n    return name\nprint(greet('greet'))\n"
    );
    let cache = context
        .units("content")?
        .ok_or("Missing dispatched unit cache")?;
    assert_eq!(cache.units.len(), 2);
    assert!(cache.units.iter().all(|unit| unit.body.is_some()));
    context.dispose();
    Ok(())
}

#[tokio::test]
async fn dispatch_generates_and_validates_multifile_python_projects() -> TestResult {
    let units: Units = serde_json::from_str(include_str!("python-fixtures/unit-generation.json"))?;
    let mut script = vec![
        json!({"slot":"package_name","answer":{"value":"helpers"}}),
        json!({"slot":"module_count","answer":"1"}),
        json!({"slot":"module_0_name","answer":{"value":"greeting"}}),
    ];
    script.extend(units.decomposition.into_iter().filter(|entry| {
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
    script.extend(units.main);
    let context = RunContext::new();
    let decisions = fixture::decisions(fixture::provider(script), &context);
    let updates = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&updates);
    let mut options = fixture::options();
    options.on_text = Some(Arc::new(move |update| {
        captured.lock().unwrap().push(update);
        Box::pin(async { Ok(()) })
    }));
    let mut state = fixture::state(
        "Write a Python package helpers.greeting with greet(name) and shout; print greet.",
    );
    state.insert("action".to_owned(), json!("write_files"));
    let manifest = generate_text(&decisions, &state, "files", "Project files.", &options).await?;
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
            .ok_or("Missing project line map")?[&2]
            .unit
            .as_deref(),
        Some("greet")
    );
    assert_completion(&updates.lock().unwrap(), &manifest)?;
    context.dispose();
    Ok(())
}
