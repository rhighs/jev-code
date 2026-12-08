use std::sync::Arc;

use jev_core::ast_adapters::{AstAdapter, AstRegistry, bundled_ast_adapters, python_ast_adapter};
use jev_sdk::Signal;
use serde_json::json;

fn adapter(id: &str, extension: &str) -> AstAdapter {
    AstAdapter {
        id: id.to_owned(),
        extensions: vec![extension.to_owned()],
        languages: vec![id.to_owned()],
        generate: Arc::new(|_, _, _, _| Box::pin(async { Ok("{}\n".to_owned()) })),
        validate: Arc::new(|_, _, _| Box::pin(async { Ok(()) })),
        project: None,
    }
}

#[test]
fn bundled_registry_has_python_and_every_language_dialect() {
    let registry = AstRegistry::default();
    assert_eq!(
        registry
            .list()
            .iter()
            .map(|adapter| adapter.id.as_str())
            .collect::<Vec<_>>(),
        [
            "python",
            "javascript",
            "typescript",
            "c",
            "rust",
            "go",
            "lua",
            "ruby"
        ]
    );
    for (path, expected) in [
        ("main.py", "python"),
        ("main.JS", "javascript"),
        ("main.mjs", "javascript"),
        ("main.cjs", "javascript"),
        ("main.ts", "typescript"),
        ("main.c", "c"),
        ("main.rs", "rust"),
        ("main.go", "go"),
        ("main.lua", "lua"),
        ("main.rb", "ruby"),
    ] {
        let resolved = registry
            .resolve(
                json!({"argumentsSoFar": {"path": path}})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(resolved.id, expected, "{path}");
    }
    let python = python_ast_adapter();
    assert!(python.project.is_some());
    assert!(
        bundled_ast_adapters()
            .iter()
            .all(|adapter| adapter.project.is_none())
    );
    assert_eq!(AstRegistry::new(Vec::new(), false).unwrap().list().len(), 1);
}

#[test]
fn path_overrides_prompt_and_unknown_extensions_do_not_fall_back_to_prompt() {
    let registry = AstRegistry::new(vec![adapter("json", ".json")], true).unwrap();
    for (state, expected) in [
        (
            json!({"argumentsSoFar":{"path":"config.json"},"task":{"prompt":"Use Python"}}),
            Some("json"),
        ),
        (
            json!({"argumentsSoFar":{"path":"notes.txt"},"task":{"prompt":"Use Python"}}),
            None,
        ),
        (
            json!({"task":{"prompt":"Write this in Python"}}),
            Some("python"),
        ),
        (
            json!({"task":{"prompt":"Python, no use a.json"}}),
            Some("json"),
        ),
        (
            json!({"task":{"prompt":"Write Python", "updates":["Use JSON instead"]}}),
            Some("json"),
        ),
        (
            json!({"task":{"prompt":"Typescript then javascript"}}),
            Some("javascript"),
        ),
        (json!({"task":{"prompt":"pythonic rusted golangish"}}), None),
        (json!({"task":{"prompt":"golang"}}), Some("go")),
    ] {
        assert_eq!(
            registry
                .resolve(state.as_object().unwrap())
                .as_ref()
                .map(|adapter| adapter.id.as_str()),
            expected,
            "{state}"
        );
    }
}

#[test]
fn rejects_invalid_ids_extensions_languages_duplicates_and_conflicts() {
    let mut registry = AstRegistry::new(vec![adapter("json", ".json")], true).unwrap();
    let mut invalid = Vec::new();
    for id in ["", "UPPER", "a/b", &"a".repeat(65)] {
        invalid.push((adapter(id, ".abc"), "valid id"));
    }
    for extensions in [vec![], vec!["json"], vec![".JSON"], vec![".a-b"]] {
        let mut candidate = adapter("other", ".abc");
        candidate.extensions = extensions.into_iter().map(str::to_owned).collect();
        invalid.push((candidate, "Invalid AST extensions"));
    }
    for languages in [vec![], vec!["JSON"], vec!["has space"], vec!["two.words"]] {
        let mut candidate = adapter("other", ".abc");
        candidate.languages = languages.into_iter().map(str::to_owned).collect();
        invalid.push((candidate, "Invalid AST languages"));
    }
    invalid.extend([
        (adapter("json", ".abc"), "Duplicate AST adapter"),
        (adapter("other", ".json"), "Conflicting AST extension"),
        (adapter("other", ".py"), "Conflicting AST extension"),
    ]);
    let mut language_conflict = adapter("other", ".abc");
    language_conflict.languages = vec!["json".to_owned()];
    invalid.push((language_conflict, "Conflicting AST language"));
    for (candidate, message) in invalid {
        assert!(
            registry
                .register(candidate)
                .unwrap_err()
                .message()
                .contains(message)
        );
    }
    assert_eq!(registry.list().len(), 9);
}

#[tokio::test]
async fn python_validation_rejects_bad_source_without_executing_good_source() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("must-not-run");
    let context = jev_core::run_context::RunContext::new();
    let adapter = python_ast_adapter();
    let source = format!(
        "open({:?}, 'w').write('executed')\n",
        marker.to_str().unwrap()
    );
    (adapter.validate)(&source, &Signal::never(), &context)
        .await
        .unwrap();
    assert!(!marker.exists());
    assert!(
        (adapter.validate)("return 1\n", &Signal::never(), &context)
            .await
            .unwrap_err()
            .message()
            .contains("outside function")
    );
}
