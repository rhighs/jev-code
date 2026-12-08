use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use jev_core::ast_adapters::{
    AstAdapter, AstRegistry, bundled_ast_adapters, install_ast_module, list_installed_ast_config,
    load_ast_module, load_installed_asts, python_ast_adapter, remove_ast_adapter,
};
use jev_sdk::{Result, Signal};
use serde_json::{Value, json};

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

async fn config(root: &Path, value: &Value) -> Result<()> {
    tokio::fs::create_dir_all(root.join(".jev")).await?;
    tokio::fs::write(root.join(".jev/asts.json"), value.to_string()).await?;
    Ok(())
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

#[test]
fn returned_adapters_are_owned_snapshots() {
    let mut registry = AstRegistry::new(vec![adapter("json", ".json")], true).unwrap();
    let mut list = registry.list();
    list.last_mut().unwrap().extensions.push(".py".to_owned());
    let state = json!({"argumentsSoFar":{"path":"config.json"}});
    let mut resolved = registry.resolve(state.as_object().unwrap()).unwrap();
    resolved.extensions.clear();
    resolved.languages.push("python".to_owned());
    registry.register(adapter("xml", ".xml")).unwrap();
    assert_eq!(
        registry
            .resolve(state.as_object().unwrap())
            .unwrap()
            .extensions,
        [".json"]
    );
    assert_eq!(
        registry
            .resolve(json!({"task":{"prompt":"Python"}}).as_object().unwrap())
            .unwrap()
            .id,
        "python"
    );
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

#[tokio::test]
async fn builtin_configuration_is_a_no_op_and_external_modules_are_rejected() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert!(list_installed_ast_config(root.path()).await?.is_empty());
    config(
        root.path(),
        &json!({"version":1,"adapters":[{"id":"typescript","module":"builtin:typescript"}]}),
    )
    .await?;
    assert_eq!(
        list_installed_ast_config(root.path()).await?[0].module,
        "builtin:typescript"
    );
    assert!(load_installed_asts(root.path()).await?.is_empty());
    assert!(!root.path().join(".jev/asts.trusted").exists());
    for module in ["./json.mjs", "some-package", "/tmp/json.mjs"] {
        config(
            root.path(),
            &json!({"version":1,"adapters":[{"id":"json","module":module}]}),
        )
        .await?;
        let error = load_installed_asts(root.path()).await.err().unwrap();
        assert!(error.message().contains("not supported by the Rust build"));
    }
    assert_eq!(load_ast_module("builtin:typescript")?[0].id, "typescript");
    assert!(
        load_ast_module("builtin:missing")
            .err()
            .unwrap()
            .message()
            .contains("Unknown bundled AST adapter")
    );
    config(
        root.path(),
        &json!({"version":1,"adapters":[{"id":"wrong","module":"builtin:typescript"}]}),
    )
    .await?;
    assert!(
        load_installed_asts(root.path())
            .await
            .err()
            .unwrap()
            .message()
            .contains("is missing from")
    );
    assert_eq!(
        install_ast_module(root.path(), "builtin:rust").await?,
        ["rust"]
    );
    Ok(())
}

#[tokio::test]
async fn configuration_shape_and_entry_limit_are_checked() -> Result<()> {
    let root = tempfile::tempdir()?;
    for value in [
        Value::Null,
        json!({}),
        json!({"version":2,"adapters":[]}),
        json!({"version":1,"adapters":{}}),
        json!({"version":1,"adapters":[{"id":1,"module":"x"}]}),
        json!({"version":1,"adapters":[{"id":"x"}]}),
        json!({"version":1,"adapters":vec![json!({"id":"x","module":"x"});65]}),
    ] {
        config(root.path(), &value).await?;
        assert_eq!(
            list_installed_ast_config(root.path())
                .await
                .unwrap_err()
                .message(),
            "Invalid .jev/asts.json configuration."
        );
    }
    tokio::fs::write(root.path().join(".jev/asts.json"), "{").await?;
    assert_eq!(
        list_installed_ast_config(root.path())
            .await
            .unwrap_err()
            .message(),
        "Invalid .jev/asts.json configuration."
    );
    Ok(())
}

#[tokio::test]
async fn removing_legacy_entries_is_atomic_locked_and_releases_the_lock_on_failure() -> Result<()> {
    let root = tempfile::tempdir()?;
    let original = json!({"version":1,"adapters":[{"id":"json","module":"./json.mjs"},{"id":"typescript","module":"builtin:typescript"}]});
    config(root.path(), &original).await?;
    tokio::fs::write(root.path().join(".jev/asts.lock"), "held").await?;
    assert!(
        remove_ast_adapter(root.path(), "json")
            .await
            .unwrap_err()
            .message()
            .contains("busy or inaccessible")
    );
    assert_eq!(
        tokio::fs::read_to_string(root.path().join(".jev/asts.lock")).await?,
        "held"
    );
    tokio::fs::remove_file(root.path().join(".jev/asts.lock")).await?;
    assert!(
        remove_ast_adapter(root.path(), "absent")
            .await
            .unwrap_err()
            .message()
            .contains("No installed AST adapter")
    );
    assert!(!root.path().join(".jev/asts.lock").exists());
    assert_eq!(
        serde_json::from_str::<Value>(
            &tokio::fs::read_to_string(root.path().join(".jev/asts.json")).await?
        )?,
        original
    );
    remove_ast_adapter(root.path(), "json").await?;
    assert_eq!(list_installed_ast_config(root.path()).await?.len(), 1);
    assert!(load_installed_asts(root.path()).await?.is_empty());
    remove_ast_adapter(root.path(), "typescript").await?;
    assert!(list_installed_ast_config(root.path()).await?.is_empty());
    assert!(!root.path().join(".jev/asts.lock").exists());
    assert!(!root.path().join(".jev/asts.trusted").exists());
    Ok(())
}

#[tokio::test]
async fn configuration_cannot_escape_through_a_symlink() -> Result<()> {
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    config(root.path(), &json!({"version":1,"adapters":[]})).await?;
    tokio::fs::remove_file(root.path().join(".jev/asts.json")).await?;
    let target = outside.path().join("config.json");
    tokio::fs::write(&target, "{\"version\":1,\"adapters\":[]}").await?;
    symlink(&target, root.path().join(".jev/asts.json"))?;
    assert!(
        list_installed_ast_config(root.path())
            .await
            .unwrap_err()
            .message()
            .contains("Path escapes workspace")
    );
    assert!(
        remove_ast_adapter(root.path(), "json")
            .await
            .unwrap_err()
            .message()
            .contains("Path escapes workspace")
    );
    assert_eq!(
        tokio::fs::read_to_string(target).await?,
        "{\"version\":1,\"adapters\":[]}"
    );
    Ok(())
}
