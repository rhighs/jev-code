pub use crate::python_generation::{
    PythonGeneration, RepairOutcome, RepairReplay, RepairedPython, generate_python_ast,
    generate_python_ast_files, generate_python_project, repair_python_failure, unit_cache_target,
};
use std::collections::HashSet;
use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use jev_sdk::signal::Signal;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::decision_context::PENDING;
use crate::pattern::Pattern;
use crate::python_nodes::{Vocab, name, node};
use crate::python_units::UnitRepair;
use crate::python_worker::{PythonCall, PythonOperation};
use crate::run_context::{PythonNode, RunContext};
use crate::types::{Error, Result};
use crate::vocab::{
    identifier_candidates, number_candidates, objective_words, phrase_literals, quoted_literals,
    string_candidates, string_pieces,
};

const KEYWORDS: &str = "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield match case";
const SEEDS: [&str; 17] = [
    "message", "result", "value", "i", "main", "add", "a", "b", "guess", "target", "attempts",
    "randint", "append", "read", "write", "strip", "lower",
];
const STATEMENT_LISTS: [&str; 3] = ["body", "orelse", "finalbody"];
const CANDIDATE_REASONS: [&str; 4] = ["compile", "undefined", "arity", "return"];
const MAX_PURPOSES: usize = 160;
const INVALID_MANIFEST: &str = "files must be a JSON manifest of path to content.";

pub static MANIFEST_PATH: Pattern =
    Pattern::new(r"^(?:[A-Za-z_][A-Za-z0-9_]*/)*[A-Za-z_][A-Za-z0-9_]*\.py$");
static FILE_NAME: Pattern = Pattern::new(r"\b[A-Za-z_][A-Za-z_0-9-]*\.[a-z]{1,5}\b");

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateSpec {
    pub name: String,
    pub params: Vec<String>,
    pub peers: IndexMap<String, u64>,
    pub wants_return: bool,
}

#[must_use]
pub fn preview_tree(value: &Value, field: &str) -> Value {
    match value {
        Value::Array(items) if items.is_empty() && field == "body" => {
            json!([node("Pass", json!({}))])
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| preview_tree(item, field)).collect())
        }
        Value::Object(fields) => {
            let kind = fields.get("_type").and_then(Value::as_str);
            if kind == Some("Hole") {
                return if STATEMENT_LISTS.contains(&field) {
                    node("Expr", json!({ "value": name(PENDING, false) }))
                } else {
                    name(PENDING, false)
                };
            }
            let module = kind == Some("Module");
            Value::Object(
                fields
                    .iter()
                    .map(|(key, child)| {
                        let empty_module_body =
                            module && key == "body" && child.as_array().is_some_and(Vec::is_empty);
                        let preview = if empty_module_body {
                            json!([])
                        } else {
                            preview_tree(child, key)
                        };
                        (key.clone(), preview)
                    })
                    .collect::<Map<_, _>>(),
            )
        }
        _ => value.clone(),
    }
}

async fn bridge(
    context: &RunContext,
    operation: PythonOperation,
    payload: &Value,
    signal: &Signal,
    max_bytes: usize,
) -> Result<Value> {
    context
        .python_worker()?
        .run(
            operation,
            payload,
            PythonCall::new(signal).with_max_bytes(max_bytes),
        )
        .await
}

pub async fn unparse_python(
    tree: &PythonNode,
    signal: &Signal,
    max_bytes: usize,
    context: &RunContext,
) -> Result<String> {
    let source = bridge(context, PythonOperation::Unparse, tree, signal, max_bytes).await?;
    source
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::failed("Python returned invalid source."))
}

pub async fn validate_python_source(
    source: &str,
    signal: &Signal,
    context: &RunContext,
) -> Result<()> {
    let payload = Value::from(source);
    bridge(
        context,
        PythonOperation::Source,
        &payload,
        signal,
        source.len().max(1),
    )
    .await?;
    Ok(())
}

pub fn parse_manifest(text: &str) -> Result<IndexMap<String, String>> {
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(text) else {
        return Err(Error::failed(INVALID_MANIFEST));
    };
    if raw.is_empty() {
        return Err(Error::failed("files manifest is empty."));
    }
    raw.into_iter()
        .map(|(path, content)| {
            if !MANIFEST_PATH.is_match(&path) {
                return Err(Error::failed(format!("Invalid manifest path: {path}")));
            }
            match content {
                Value::String(content) => Ok((path, content)),
                _ => Err(Error::failed(format!(
                    "Manifest content for {path} must be a string."
                ))),
            }
        })
        .collect()
}

pub async fn validate_python_project(
    files: &IndexMap<String, String>,
    signal: &Signal,
    dir: Option<&Path>,
    context: &RunContext,
) -> Result<()> {
    if signal.aborted() {
        return Err(Error::Cancelled {
            message: signal
                .reason()
                .unwrap_or_else(|| "Run cancelled.".to_owned()),
        });
    }
    if let Some(path) = files.keys().find(|path| !MANIFEST_PATH.is_match(path)) {
        return Err(Error::failed(format!("Invalid manifest path: {path}")));
    }
    let scratch = match dir {
        Some(_) => None,
        None => Some(tempfile::Builder::new().prefix("jev-project-").tempdir()?),
    };
    let root = dir
        .or_else(|| scratch.as_ref().map(tempfile::TempDir::path))
        .unwrap_or(Path::new("."));
    for (path, content) in files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&target, content).await?;
    }
    let payload = json!({ "root": root, "paths": files.keys().collect::<Vec<_>>() });
    bridge(context, PythonOperation::Project, &payload, signal, 16).await?;
    Ok(())
}

pub async fn diagnose_candidate(
    source: &str,
    spec: &CandidateSpec,
    signal: &Signal,
    context: &RunContext,
) -> Result<Option<UnitRepair>> {
    let mut payload = serde_json::to_value(spec)?;
    if let Some(fields) = payload.as_object_mut() {
        fields.insert("source".to_owned(), Value::from(source));
    }
    let raw = bridge(context, PythonOperation::Candidate, &payload, signal, 512).await?;
    let Some(result) = raw.as_object() else {
        return Err(Error::failed(format!(
            "Python candidate check returned an invalid result: {raw}"
        )));
    };
    let reason = result.get("reason").and_then(Value::as_str);
    if reason == Some("ok") {
        return Ok(None);
    }
    let Some(reason) = reason.filter(|reason| CANDIDATE_REASONS.contains(reason)) else {
        return Err(Error::failed(format!(
            "Python candidate check returned an invalid reason: {raw}"
        )));
    };
    Ok(Some(UnitRepair {
        reason: reason.to_owned(),
        symbol: result
            .get("symbol")
            .and_then(Value::as_str)
            .map(str::to_owned),
        snippet: None,
    }))
}

pub async fn check_candidate(
    source: &str,
    spec: &CandidateSpec,
    signal: &Signal,
    context: &RunContext,
) -> Result<Option<String>> {
    Ok(diagnose_candidate(source, spec, signal, context)
        .await?
        .map(|diagnosis| diagnosis.reason))
}

#[must_use]
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.split(' ').any(|keyword| keyword == word)
}

#[must_use]
pub fn vocabulary(objective: &str) -> Vocab {
    let words = objective_words(objective);
    let keywords: HashSet<String> = KEYWORDS.split(' ').map(str::to_owned).collect();
    let seeds: Vec<String> = SEEDS.iter().map(|seed| (*seed).to_owned()).collect();
    let identifiers = identifier_candidates(&words, &keywords, &seeds);
    let literals: Vec<String> = quoted_literals(objective)
        .into_iter()
        .chain(FILE_NAME.find_all(objective).into_iter().map(str::to_owned))
        .chain(phrase_literals(&words))
        .collect();
    let strings = string_candidates(&literals);
    let mut purposes = IndexSet::new();
    for start in 0..words.len() {
        for end in start + 1..=(start + 4).min(words.len()) {
            purposes.insert(words[start..end].join(" ").to_lowercase());
        }
    }
    let pieces = string_pieces(objective, &words, &identifiers);
    Vocab {
        numbers: number_candidates(objective),
        purposes: purposes.into_iter().take(MAX_PURPOSES).collect(),
        words,
        identifiers,
        strings,
        pieces,
    }
}

#[cfg(test)]
mod tests {
    use jev_sdk::signal::AbortController;

    use super::*;

    fn module(body: Value) -> Value {
        json!({ "_type": "Module", "body": body, "type_ignores": [] })
    }

    fn message(error: Error) -> String {
        error.to_string()
    }

    #[tokio::test]
    async fn completed_empty_modules_and_byte_limits_are_validated_without_executing_source() {
        let context = RunContext::new();
        let never = Signal::never();
        assert_eq!(
            unparse_python(&module(json!([])), &never, 256_000, &context)
                .await
                .unwrap(),
            ""
        );
        let long = module(
            json!([{ "_type": "Expr", "value": { "_type": "Constant", "value": "long text", "kind": null } }]),
        );
        let error = unparse_python(&long, &never, 1, &context)
            .await
            .unwrap_err();
        assert!(message(error).contains("byte budget"));
        let controller = AbortController::new();
        controller.abort("Cancelled");
        let error = unparse_python(&module(json!([])), &controller.signal(), 256_000, &context)
            .await
            .unwrap_err();
        assert_eq!(message(error), "Cancelled");
    }

    #[tokio::test]
    async fn invalid_trees_and_sources_are_rejected_by_python() {
        let context = RunContext::new();
        let never = Signal::never();
        let outside = module(
            json!([{ "_type": "Return", "value": { "_type": "Constant", "value": 1, "kind": null } }]),
        );
        let error = unparse_python(&outside, &never, 256_000, &context)
            .await
            .unwrap_err();
        assert!(message(error).contains("outside function"));
        let hole = module(json!([{ "_type": "Hole" }]));
        let error = unparse_python(&hole, &never, 256_000, &context)
            .await
            .unwrap_err();
        assert!(message(error).contains("Invalid AST node"));
        validate_python_source("value = 1\n", &never, &context)
            .await
            .unwrap();
        let error = validate_python_source("return 1\n", &never, &context)
            .await
            .unwrap_err();
        assert!(message(error).contains("outside function"));
    }

    #[tokio::test]
    async fn candidates_report_the_first_static_reason_and_symbol() {
        let context = RunContext::new();
        let never = Signal::never();
        let spec = CandidateSpec {
            name: "f".to_owned(),
            params: vec!["x".to_owned()],
            wants_return: true,
            ..CandidateSpec::default()
        };
        let undefined = diagnose_candidate("def f(x):\n    return y\n", &spec, &never, &context)
            .await
            .unwrap();
        assert_eq!(
            undefined.as_ref().map(|repair| repair.reason.as_str()),
            Some("undefined")
        );
        assert_eq!(
            undefined.and_then(|repair| repair.symbol).as_deref(),
            Some("y")
        );
        let ok = check_candidate("def f(x):\n    return x\n", &spec, &never, &context)
            .await
            .unwrap();
        assert_eq!(ok, None);
        let missing = check_candidate("def f(x):\n    print(x)\n", &spec, &never, &context)
            .await
            .unwrap();
        assert_eq!(missing.as_deref(), Some("return"));
        assert_eq!(context.python_worker().unwrap().spawn_count(), 1);
    }

    #[tokio::test]
    async fn project_validation_resolves_imports_on_disk_only() {
        let context = RunContext::new();
        let never = Signal::never();
        let valid = IndexMap::from([
            (
                "main.py".to_owned(),
                "from app.core import run\nrun()\n".to_owned(),
            ),
            ("app/__init__.py".to_owned(), String::new()),
            (
                "app/core.py".to_owned(),
                "def run():\n    return 1\n".to_owned(),
            ),
        ]);
        validate_python_project(&valid, &never, None, &context)
            .await
            .unwrap();
        let invalid = IndexMap::from([("main.py".to_owned(), "import missing.pkg\n".to_owned())]);
        let error = validate_python_project(&invalid, &never, None, &context)
            .await
            .unwrap_err();
        assert!(message(error).contains("cannot resolve import missing.pkg"));
        let unsafe_path = IndexMap::from([("../escape.py".to_owned(), String::new())]);
        let error = validate_python_project(&unsafe_path, &never, None, &context)
            .await
            .unwrap_err();
        assert_eq!(message(error), "Invalid manifest path: ../escape.py");
    }

    #[test]
    fn manifests_must_map_python_paths_to_strings() {
        let files = parse_manifest(r#"{"main.py":"print(1)\n","app/core.py":""}"#).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["main.py", "app/core.py"]);
        for (text, expected) in [
            ("not json", INVALID_MANIFEST),
            ("[]", INVALID_MANIFEST),
            ("{}", "files manifest is empty."),
            (r#"{"main.txt":""}"#, "Invalid manifest path: main.txt"),
            (
                r#"{"main.py":1}"#,
                "Manifest content for main.py must be a string.",
            ),
        ] {
            assert_eq!(parse_manifest(text).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn previews_replace_holes_and_pad_empty_bodies() {
        let tree = module(json!([
            { "_type": "Hole" },
            { "_type": "FunctionDef", "name": "f", "body": [], "value": { "_type": "Hole" } }
        ]));
        let preview = preview_tree(&tree, "");
        assert_eq!(
            preview["body"][0],
            node("Expr", json!({ "value": name(PENDING, false) }))
        );
        assert_eq!(preview["body"][1]["body"], json!([node("Pass", json!({}))]));
        assert_eq!(preview["body"][1]["value"], name(PENDING, false));
        assert_eq!(preview_tree(&module(json!([])), "")["body"], json!([]));
    }

    #[test]
    fn vocabulary_collects_identifiers_file_names_and_bounded_purposes() {
        let vocab = vocabulary("Read notes.txt and print the count of lines");
        assert!(vocab.identifiers.contains(&"notes".to_owned()));
        assert!(!vocab.identifiers.contains(&"and".to_owned()));
        assert!(vocab.strings.contains(&"notes.txt".to_owned()));
        assert!(vocab.purposes.contains(&"print the count of".to_owned()));
        assert!(vocab.purposes.len() <= MAX_PURPOSES);
        assert!(vocabulary("").purposes.is_empty());
    }
}
