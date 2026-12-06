#[path = "python-fixtures/mod.rs"]
mod fixture;

use jev_core::python_ast;
use jev_core::python_units;
use jev_core::run_context::{self, RunContext};
use jev_core::types::RepairKind;
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn module_repair_substitutes_one_leaf_without_provider_requests()
-> Result<(), Box<dyn std::error::Error>> {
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
    let attribution = python_units::attribute_failure(&context, "Traceback (most recent call last):\n  File \"/ws/main.py\", line 1, in <module>\n    print(1 / 0)\nZeroDivisionError: division by zero", "/ws")?.ok_or("Missing repair attribution")?;
    let path = context.path_for(&run_context::attempt_scope("main.py", None, None, None))?;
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
    assert_eq!(
        context
            .decision_entry(attribution.decision_id.ok_or("Missing decision id")?)?
            .ok_or("Missing repair result")?
            .chosen,
        repaired.outcome.forced.ok_or("Missing forced label")?
    );
    assert!(
        !context
            .path_for(&run_context::attempt_scope("main.py", None, None, None))?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn unit_repair_replays_the_unit_and_module_without_requests()
-> Result<(), Box<dyn std::error::Error>> {
    let context = RunContext::new();
    let provider = fixture::provider(vec![
        json!({"slot":"unit_count", "answer":"1"}),
        json!({"slot":"unit_0_name", "answer":{"value":"greet"}}),
        json!({"slot":"unit_0_arity", "answer":"1"}),
        json!({"slot":"unit_0_purpose", "answer":{"value":"greet"}}),
        json!({"slot":"unit_0_parameter_0", "answer":{"value":"name"}}),
        json!({"unit":"greet", "slot":"function_body", "answer":"return"}),
        json!({"unit":"greet", "slot":"expression", "answer":"string"}),
        json!({"unit":"greet", "slot":"string", "answer":{"value":"greet"}, "runnerUp":{"value":"shout"}}),
        json!({"slot":"module_body", "answer":"expr", "once":true}),
        json!({"slot":"expression", "answer":"call"}),
        json!({"slot":"callee", "answer":{"value":"print"}}),
        json!({"slot":"argument_count", "answer":"1"}),
        json!({"slot":"argument_0", "answer":"string"}),
        json!({"slot":"string", "answer":{"value":"greet"}}),
        json!({"slot":"module_body", "answer":"finish"}),
    ]);
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    python_ast::generate_python_ast(
        &decisions,
        &fixture::state("Write Python greet(name) and shout, then print greet."),
        "content",
        &fixture::options(),
    )
    .await?;
    context.adopt_written_file("content", "main.py")?;
    let attribution = python_units::attribute_failure(
        &context,
        "  File \"/ws/main.py\", line 2, in greet\n    return 'greet'\nTypeError: broken",
        "/ws",
    )?
    .ok_or("Missing repair result")?;
    assert_eq!(attribution.unit.as_deref(), Some("greet"));
    let path = context.path_for(&run_context::attempt_scope("main.py", None, None, None))?;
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
    assert_eq!(repaired.outcome.kind, RepairKind::UnitReplay);
    assert_eq!(
        repaired.files["main.py"],
        "def greet(name):\n    return 'shout'\nprint('greet')\n"
    );
    assert_eq!(provider.calls(), before);
    Ok(())
}

#[tokio::test]
async fn unknown_generation_has_no_repair() -> Result<(), Box<dyn std::error::Error>> {
    let context = RunContext::new();
    let provider = fixture::provider(Vec::new());
    let decisions = fixture::decisions(provider, &context);
    let attribution = python_units::FailureAttribution {
        target: "missing.py".to_owned(),
        path: "missing.py".to_owned(),
        field: "content".to_owned(),
        scope: None,
        unit: None,
        line: None,
        decision_id: None,
        chosen: None,
        forced: Vec::new(),
        reason: "failure".to_owned(),
    };
    assert!(
        python_ast::repair_python_failure(&decisions, &context, &attribution, &fixture::options())
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn confident_module_failure_regenerates_without_redecomposing()
-> Result<(), Box<dyn std::error::Error>> {
    let context = RunContext::new();
    let mut script = vec![json!({"slot":"unit_count","answer":"0","once":true})];
    for divisor in [0, 1] {
        script.extend([
            json!({"slot":"module_body","answer":"expr","once":true}),
            json!({"slot":"expression","answer":"call","once":true}),
            json!({"slot":"callee","answer":{"value":"print"},"once":true}),
            json!({"slot":"argument_count","answer":"1","once":true}),
            json!({"slot":"argument_0","answer":"binary","once":true}),
            json!({"slot":"operator","answer":"Div","once":true}),
            json!({"slot":"left","answer":"number","once":true}),
            json!({"slot":"right","answer":"number","once":true}),
            json!({"slot":"number","answer":{"value":1},"once":true}),
            json!({"slot":"number","answer":{"value":divisor},"once":true}),
            json!({"slot":"module_body","answer":"finish","once":true}),
        ]);
    }
    let provider = fixture::provider(script);
    let decisions = fixture::decisions(Arc::clone(&provider), &context);
    assert_eq!(
        python_ast::generate_python_ast(
            &decisions,
            &fixture::state("Print a division result."),
            "content",
            &fixture::options()
        )
        .await?,
        "print(1 / 0)\n"
    );
    context.adopt_written_file("content", "main.py")?;
    let attribution = python_units::attribute_failure(&context, "  File \"/ws/main.py\", line 1, in <module>\n    print(1 / 0)\nZeroDivisionError: division by zero", "/ws")?.ok_or("Missing attribution")?;
    let before = provider.calls();
    let repaired =
        python_ast::repair_python_failure(&decisions, &context, &attribution, &fixture::options())
            .await?
            .ok_or("Missing repair")?;
    assert_eq!(repaired.outcome.kind, RepairKind::ModuleRegeneration);
    assert_eq!(repaired.files["main.py"], "print(1 / 1)\n");
    assert!(
        repaired
            .outcome
            .notes
            .iter()
            .any(|note| note.contains("not a near-tie"))
    );
    assert!(provider.calls() > before);
    context.dispose();
    Ok(())
}
