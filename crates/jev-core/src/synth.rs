use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ast_adapters::AstRegistry;
use crate::bash_ast;
use crate::client::DecisionProvider;
use crate::decisions::{Decisions, State};
use crate::error::{Error, Result};
use crate::generation::{self, GenerateOptions};
use crate::run_context::RunContext;
use crate::signal::Signal;
use crate::tools;
use crate::workspace;

const DEFAULT_MAX_REQUESTS: u64 = 256;
const DEFAULT_MAX_STEPS: usize = 256;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_CONCURRENCY: usize = 4;
const DEFAULT_SEARCH_WIDTH: usize = 1;
const DEFAULT_MAX_BYTES: usize = 256_000;
const MAX_LIMIT: u64 = 2_147_483_647;
const MAX_CONCURRENCY: usize = 16;
const MAX_SEARCH_WIDTH: usize = 8;
const MAX_BASH_INLINE_CONTEXT_BYTES: usize = 8_000;
const CONTENT_DESCRIPTION: &str = "Exact complete file contents, without presentation fences.";

#[derive(Clone, Copy)]
struct LanguageSpec {
    id: &'static str,
    extensions: &'static [&'static str],
    aliases: &'static [&'static str],
    default_path: &'static str,
    validator: &'static str,
}

const LANGUAGES: [LanguageSpec; 9] = [
    LanguageSpec {
        id: "python",
        extensions: &[".py"],
        aliases: &["python", "py", "python3"],
        default_path: "main.py",
        validator: "python3 ast.parse",
    },
    LanguageSpec {
        id: "javascript",
        extensions: &[".js", ".mjs", ".cjs", ".jsx"],
        aliases: &["javascript", "js", "node", "mjs", "cjs", "jsx"],
        default_path: "main.js",
        validator: "oxc_parser",
    },
    LanguageSpec {
        id: "typescript",
        extensions: &[".ts", ".tsx", ".mts", ".cts"],
        aliases: &["typescript", "ts", "tsx", "mts", "cts"],
        default_path: "main.ts",
        validator: "oxc_parser",
    },
    LanguageSpec {
        id: "bash",
        extensions: &[".sh", ".bash"],
        aliases: &["bash", "sh", "shell"],
        default_path: "main.sh",
        validator: "bash -n",
    },
    LanguageSpec {
        id: "c",
        extensions: &[".c"],
        aliases: &["c"],
        default_path: "main.c",
        validator: "gcc/clang -fsyntax-only",
    },
    LanguageSpec {
        id: "rust",
        extensions: &[".rs"],
        aliases: &["rust", "rs"],
        default_path: "main.rs",
        validator: "rustc --emit=metadata",
    },
    LanguageSpec {
        id: "go",
        extensions: &[".go"],
        aliases: &["go", "golang"],
        default_path: "main.go",
        validator: "go vet",
    },
    LanguageSpec {
        id: "lua",
        extensions: &[".lua"],
        aliases: &["lua"],
        default_path: "main.lua",
        validator: "luac -p",
    },
    LanguageSpec {
        id: "ruby",
        extensions: &[".rb"],
        aliases: &["ruby", "rb"],
        default_path: "main.rb",
        validator: "ruby -c",
    },
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthRequest {
    pub prompt: String,
    pub language: Option<String>,
    pub path: Option<String>,
    pub context: Option<String>,
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub allow_outside_workspace: bool,
    pub max_requests: Option<u64>,
    pub max_steps: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub concurrency: Option<usize>,
    pub search_width: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SynthResponse {
    pub ok: bool,
    pub language: String,
    pub validator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub written: bool,
    pub code: String,
    pub requests: u64,
    pub decisions: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguageInfo {
    pub id: &'static str,
    pub extensions: Vec<&'static str>,
    pub validator: &'static str,
}

struct ContextGuard(RunContext);

impl Drop for ContextGuard {
    fn drop(&mut self) {
        self.0.dispose();
    }
}

#[must_use]
pub fn list_languages() -> Vec<LanguageInfo> {
    LANGUAGES
        .iter()
        .map(|spec| LanguageInfo {
            id: spec.id,
            extensions: spec.extensions.to_vec(),
            validator: spec.validator,
        })
        .collect()
}

#[must_use]
pub fn normalize_language(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let candidate = trimmed.strip_prefix('.').unwrap_or(&trimmed);
    if candidate.is_empty() {
        return None;
    }
    LANGUAGES
        .iter()
        .find(|spec| spec.id == candidate || spec.aliases.contains(&candidate))
        .map(|spec| spec.id)
}

fn spec_by_id(id: &str) -> Option<LanguageSpec> {
    LANGUAGES.iter().find(|spec| spec.id == id).copied()
}

fn spec_from_path(path: &str) -> Option<LanguageSpec> {
    let lower = path.trim().to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|spec| spec.extensions.iter().any(|ext| lower.ends_with(ext)))
        .copied()
}

fn supported_language_list() -> String {
    LANGUAGES
        .iter()
        .map(|spec| spec.id)
        .collect::<Vec<_>>()
        .join(", ")
}

fn clean_optional(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn has_word(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(index, _)| {
        let before = haystack[..index].chars().next_back();
        let after = haystack[index + needle.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

fn has_extension(haystack: &str, extension: &str) -> bool {
    haystack.match_indices(extension).any(|(index, _)| {
        let after = haystack[index + extension.len()..].chars().next();
        !after.is_some_and(is_word_char)
    })
}

fn mentions_bash(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    has_word(&lower, "bash")
        || has_word(&lower, "shell")
        || has_extension(&lower, ".sh")
        || has_extension(&lower, ".bash")
}

fn resolve_language(
    registry: &AstRegistry,
    request: &SynthRequest,
    prompt: &str,
) -> Result<LanguageSpec> {
    if let Some(raw) = request.language.as_deref() {
        return normalize_language(raw).and_then(spec_by_id).ok_or_else(|| {
            Error::failed(format!(
                "Unsupported language: {}. Supported languages: {}.",
                raw.trim(),
                supported_language_list()
            ))
        });
    }
    if let Some(path) = clean_optional(request.path.as_deref())
        && let Some(spec) = spec_from_path(path)
    {
        return Ok(spec);
    }
    let prompt_state = State::from_iter([("task".to_owned(), json!({ "prompt": prompt }))]);
    if let Some(adapter) = registry.resolve(&prompt_state)
        && let Some(spec) = spec_by_id(&adapter.id)
    {
        return Ok(spec);
    }
    if mentions_bash(prompt)
        && let Some(spec) = spec_by_id("bash")
    {
        return Ok(spec);
    }
    Err(Error::failed(format!(
        "Unable to determine target language; specify language or path. Supported languages: {}.",
        supported_language_list()
    )))
}

struct SynthLimits {
    max_requests: u64,
    max_steps: usize,
    timeout_ms: u64,
    concurrency: usize,
    search_width: usize,
}

fn validate_limits(request: &SynthRequest) -> Result<SynthLimits> {
    let max_requests = request.max_requests.unwrap_or(DEFAULT_MAX_REQUESTS);
    let max_steps = request.max_steps.unwrap_or(DEFAULT_MAX_STEPS);
    let timeout_ms = request.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    let concurrency = request.concurrency.unwrap_or(DEFAULT_CONCURRENCY);
    let search_width = request.search_width.unwrap_or(DEFAULT_SEARCH_WIDTH);
    for (name, value) in [
        ("maxRequests", max_requests),
        ("maxSteps", u64::try_from(max_steps).unwrap_or(u64::MAX)),
        ("timeoutMs", timeout_ms),
    ] {
        if !(1..=MAX_LIMIT).contains(&value) {
            return Err(Error::failed(format!(
                "{name} must be a positive integer <= {MAX_LIMIT}."
            )));
        }
    }
    for (name, value, max) in [
        ("concurrency", concurrency, MAX_CONCURRENCY),
        ("searchWidth", search_width, MAX_SEARCH_WIDTH),
    ] {
        if !(1..=max).contains(&value) {
            return Err(Error::failed(format!("{name} must be 1-{max}.")));
        }
    }
    Ok(SynthLimits {
        max_requests,
        max_steps,
        timeout_ms,
        concurrency,
        search_width,
    })
}

fn build_state(
    prompt: &str,
    context: Option<&str>,
    adapter_path: &str,
    spec: LanguageSpec,
) -> State {
    let mut task = Map::new();
    task.insert("prompt".to_owned(), json!(prompt));
    if let Some(context) = context {
        if spec.id != "bash" || context.len() <= MAX_BASH_INLINE_CONTEXT_BYTES {
            task.insert("context".to_owned(), json!(context));
        }
        task.insert("updates".to_owned(), json!([context]));
    }
    let mut state = State::new();
    state.insert("task".to_owned(), Value::Object(task));
    state.insert("argumentsSoFar".to_owned(), json!({ "path": adapter_path }));
    state
}

pub async fn synthesize(
    request: SynthRequest,
    provider: Arc<dyn DecisionProvider>,
    signal: Signal,
) -> Result<SynthResponse> {
    let started = Instant::now();
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return Err(Error::failed("Synthesis prompt must be non-empty."));
    }
    let limits = validate_limits(&request)?;
    let registry = AstRegistry::default();
    let spec = resolve_language(&registry, &request, prompt)?;
    let requested_path = clean_optional(request.path.as_deref()).map(str::to_owned);
    if request.write {
        let Some(path) = requested_path.as_deref() else {
            return Err(Error::failed("write requires a non-empty path."));
        };
        let Some(root) = request.workspace.as_deref() else {
            return Err(Error::failed("write requires a workspace directory."));
        };
        workspace::resolve_workspace_path(root, path, request.allow_outside_workspace)?;
    }
    let context = clean_optional(request.context.as_deref());
    let adapter_path = requested_path
        .as_deref()
        .filter(|path| spec_from_path(path).is_some_and(|matched| matched.id == spec.id))
        .unwrap_or(spec.default_path);
    let state = build_state(prompt, context, adapter_path, spec);
    let timeout = Signal::timeout(limits.timeout_ms);
    let combined = Signal::any(&[&timeout, &signal]);
    let guard = ContextGuard(RunContext::new());
    let decision_count = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&decision_count);
    let decisions = Decisions::new(
        provider,
        limits.max_requests,
        &combined,
        limits.concurrency,
        guard.0.clone(),
        None,
    )
    .observe(Arc::new(move |data| {
        counter.fetch_add(data.questions.unwrap_or(1), Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }));
    decisions.throw_if_aborted()?;
    let mut raw_fragments = vec![prompt.to_owned()];
    if let Some(context) = context {
        raw_fragments.push(context.to_owned());
    }
    if let Some(path) = requested_path.as_deref() {
        raw_fragments.push(path.to_owned());
    }
    let options = GenerateOptions {
        max_steps: limits.max_steps,
        max_bytes: DEFAULT_MAX_BYTES,
        allow_empty: false,
        fragments: generation::fragments_from(&raw_fragments),
        ast_registry: Some(Arc::new(registry)),
        experimental_grid: false,
        grid_batch_size: None,
        concurrency: Some(limits.concurrency),
        search_width: Some(limits.search_width),
        context: Some(guard.0.clone()),
        note: None,
        on_text: None,
    };
    let code = if spec.id == "bash" {
        bash_ast::generate_bash_ast(&decisions, &state, "command", &options).await?
    } else {
        generation::generate_text(&decisions, &state, "content", CONTENT_DESCRIPTION, &options)
            .await?
    };
    decisions.throw_if_aborted()?;
    let written = if request.write {
        let Some(path) = requested_path.as_deref() else {
            return Err(Error::failed("write requires a non-empty path."));
        };
        let Some(root) = request.workspace.as_deref() else {
            return Err(Error::failed("write requires a workspace directory."));
        };
        let resolved =
            workspace::resolve_workspace_path(root, path, request.allow_outside_workspace)?;
        tools::atomic_write(&resolved, &code, &combined).await?;
        true
    } else {
        false
    };
    Ok(SynthResponse {
        ok: true,
        language: spec.id.to_owned(),
        validator: spec.validator.to_owned(),
        path: requested_path,
        written,
        code,
        requests: decisions.requests(),
        decisions: decision_count.load(Ordering::Relaxed),
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::{
        SynthRequest, SynthResponse, list_languages, normalize_language, resolve_language,
        synthesize,
    };
    use crate::ast_adapters::AstRegistry;
    use crate::client::ApiError;
    use crate::signal::{AbortController, Signal};
    use crate::testing::{self, ScriptedProvider};

    fn scripted_ast(
        script: impl Fn(&str, &[String], usize) -> String + Send + Sync + 'static,
    ) -> Arc<ScriptedProvider> {
        let seen = Mutex::new(HashMap::<String, usize>::new());
        ScriptedProvider::responder(Box::new(move |state, questions| {
            let slot = state["generation"]["slot"]
                .as_str()
                .ok_or_else(|| ApiError::Connection("missing generation.slot".into()))?;
            let criteria = questions["selection"]["criteria"]
                .as_object()
                .ok_or_else(|| ApiError::Connection("missing selection.criteria".into()))?;
            let keys = criteria.keys().cloned().collect::<Vec<_>>();
            let mut seen = seen
                .lock()
                .map_err(|error| ApiError::Connection(error.to_string()))?;
            let count = seen.entry(slot.to_owned()).or_default();
            let answer = script(slot, &keys, *count);
            *count += 1;
            let quoted = json!(answer).to_string();
            let choice = keys
                .iter()
                .find(|key| **key == answer)
                .or_else(|| {
                    criteria
                        .iter()
                        .find(|(_, value)| **value == answer || **value == quoted)
                        .map(|(key, _)| key)
                })
                .ok_or_else(|| {
                    ApiError::Connection(format!("No {answer} for {slot}: {criteria:?}"))
                })?;
            let probabilities = keys
                .iter()
                .map(|key| (key.as_str(), f64::from(key == choice)))
                .collect::<Vec<_>>();
            Ok(testing::response(json!({
                "selection": testing::choice_answer(choice, &probabilities)
            })))
        }))
    }

    fn print_hello_provider() -> Arc<ScriptedProvider> {
        scripted_ast(|slot, keys, count| match slot {
            "module_body" => if count == 0 { "print" } else { "finish" }.to_owned(),
            "printed" => "string".to_owned(),
            "string" => "hello".to_owned(),
            _ => keys.first().cloned().unwrap_or_default(),
        })
    }

    #[test]
    fn list_languages_covers_all_nine_built_in_adapters() {
        let languages = list_languages();
        let ids: Vec<&str> = languages.iter().map(|lang| lang.id).collect();
        assert_eq!(
            ids,
            vec![
                "python",
                "javascript",
                "typescript",
                "bash",
                "c",
                "rust",
                "go",
                "lua",
                "ruby"
            ]
        );
        for info in languages {
            assert!(!info.extensions.is_empty(), "{}", info.id);
            assert!(!info.validator.is_empty(), "{}", info.id);
        }
    }

    #[test]
    fn language_normalization_and_resolution_follow_priority() {
        for (raw, expected) in [
            ("python", Some("python")),
            ("PY", Some("python")),
            (".py", Some("python")),
            ("javascript", Some("javascript")),
            ("js", Some("javascript")),
            ("typescript", Some("typescript")),
            ("ts", Some("typescript")),
            ("bash", Some("bash")),
            ("sh", Some("bash")),
            ("c", Some("c")),
            ("rust", Some("rust")),
            ("rs", Some("rust")),
            ("go", Some("go")),
            ("lua", Some("lua")),
            ("ruby", Some("ruby")),
            ("rb", Some("ruby")),
            ("fortran", None),
            ("   ", None),
        ] {
            assert_eq!(normalize_language(raw), expected, "{raw}");
        }
        let registry = AstRegistry::default();
        let by_lang = SynthRequest {
            prompt: "Write a Ruby script".to_owned(),
            language: Some("ts".to_owned()),
            path: Some("main.py".to_owned()),
            ..SynthRequest::default()
        };
        assert_eq!(
            resolve_language(&registry, &by_lang, &by_lang.prompt)
                .unwrap()
                .id,
            "typescript"
        );
        let by_path = SynthRequest {
            prompt: "Write a Ruby script".to_owned(),
            path: Some("src/util.rs".to_owned()),
            ..SynthRequest::default()
        };
        assert_eq!(
            resolve_language(&registry, &by_path, &by_path.prompt)
                .unwrap()
                .id,
            "rust"
        );
        let by_prompt = SynthRequest {
            prompt: "Write a Python helper".to_owned(),
            ..SynthRequest::default()
        };
        assert_eq!(
            resolve_language(&registry, &by_prompt, &by_prompt.prompt)
                .unwrap()
                .id,
            "python"
        );
        let by_bash_prompt = SynthRequest {
            prompt: "Run a bash pipeline".to_owned(),
            ..SynthRequest::default()
        };
        assert_eq!(
            resolve_language(&registry, &by_bash_prompt, &by_bash_prompt.prompt)
                .unwrap()
                .id,
            "bash"
        );
        let unknown = SynthRequest {
            prompt: "Print hello world".to_owned(),
            ..SynthRequest::default()
        };
        assert!(resolve_language(&registry, &unknown, &unknown.prompt).is_err());
    }

    #[test]
    fn serde_shapes_match_camel_case_contract() {
        let request: SynthRequest = serde_json::from_value(json!({
            "prompt": "Print hello",
            "language": "ts",
            "maxRequests": 32,
            "maxSteps": 16,
            "timeoutMs": 5000,
            "searchWidth": 2
        }))
        .unwrap();
        assert!(!request.write);
        assert!(!request.allow_outside_workspace);
        assert_eq!(request.max_requests, Some(32));
        assert_eq!(request.max_steps, Some(16));
        assert_eq!(request.timeout_ms, Some(5000));
        assert_eq!(request.search_width, Some(2));
        let response = SynthResponse {
            ok: true,
            language: "typescript".to_owned(),
            validator: "oxc_parser".to_owned(),
            path: None,
            written: false,
            code: "console.log(\"hello\");\n".to_owned(),
            requests: 4,
            decisions: 4,
            elapsed_ms: 12,
        };
        let encoded: Value = serde_json::to_value(&response).unwrap();
        assert!(encoded.get("path").is_none());
        assert_eq!(encoded["elapsedMs"], 12);
        assert_eq!(encoded["written"], false);
    }

    #[tokio::test]
    async fn read_only_typescript_synthesis_validates_without_writing_and_forwards_context() {
        let dir = tempfile::tempdir().unwrap();
        let provider = print_hello_provider();
        let response = synthesize(
            SynthRequest {
                prompt: "Print \"hello\"".to_owned(),
                language: Some("ts".to_owned()),
                context: Some("signature: export function greet(): void".to_owned()),
                workspace: Some(dir.path().to_path_buf()),
                write: false,
                ..SynthRequest::default()
            },
            Arc::<ScriptedProvider>::clone(&provider),
            Signal::never(),
        )
        .await
        .unwrap();
        assert!(response.ok);
        assert_eq!(response.language, "typescript");
        assert_eq!(response.validator, "oxc_parser");
        assert_eq!(response.path, None);
        assert!(!response.written);
        assert_eq!(response.code, "console.log(\"hello\");\n");
        assert!(response.requests > 0);
        assert_eq!(response.decisions, response.requests);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let requests = provider.requests();
        assert!(
            requests[0].0["task"]["prompt"]
                .as_str()
                .is_some_and(|text| text.contains("signature: export function greet(): void"))
        );
    }

    #[tokio::test]
    async fn write_mode_writes_atomically_inside_workspace_and_blocks_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let provider = print_hello_provider();
        let response = synthesize(
            SynthRequest {
                prompt: "Print \"hello\"".to_owned(),
                path: Some("src/nested/hello.js".to_owned()),
                workspace: Some(dir.path().to_path_buf()),
                write: true,
                ..SynthRequest::default()
            },
            provider,
            Signal::never(),
        )
        .await
        .unwrap();
        assert!(response.ok);
        assert_eq!(response.language, "javascript");
        assert_eq!(response.path.as_deref(), Some("src/nested/hello.js"));
        assert!(response.written);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/nested/hello.js")).unwrap(),
            "console.log(\"hello\");\n"
        );

        let escape_provider = print_hello_provider();
        let escape = synthesize(
            SynthRequest {
                prompt: "Print \"hello\"".to_owned(),
                path: Some("../escape.js".to_owned()),
                workspace: Some(dir.path().to_path_buf()),
                write: true,
                allow_outside_workspace: false,
                ..SynthRequest::default()
            },
            Arc::<ScriptedProvider>::clone(&escape_provider),
            Signal::never(),
        )
        .await;
        assert!(escape.is_err());
        assert_eq!(escape_provider.calls(), 0);

        let allowed_dir = tempfile::tempdir().unwrap();
        let nested_workspace = allowed_dir.path().join("ws");
        std::fs::create_dir_all(&nested_workspace).unwrap();
        let outside_provider = print_hello_provider();
        let allowed = synthesize(
            SynthRequest {
                prompt: "Print \"hello\"".to_owned(),
                path: Some("../outside.js".to_owned()),
                workspace: Some(nested_workspace),
                write: true,
                allow_outside_workspace: true,
                ..SynthRequest::default()
            },
            outside_provider,
            Signal::never(),
        )
        .await
        .unwrap();
        assert!(allowed.written);
        assert_eq!(
            std::fs::read_to_string(allowed_dir.path().join("outside.js")).unwrap(),
            "console.log(\"hello\");\n"
        );
    }

    #[tokio::test]
    async fn bash_synthesis_validates_with_bash_n() {
        let provider = scripted_ast(|slot, keys, _| match slot {
            "plan" => "plan_0".to_owned(),
            _ => keys.first().cloned().unwrap_or_default(),
        });
        let response = synthesize(
            SynthRequest {
                prompt: "Run `echo hello`".to_owned(),
                language: Some("sh".to_owned()),
                ..SynthRequest::default()
            },
            provider,
            Signal::never(),
        )
        .await
        .unwrap();
        assert!(response.ok);
        assert_eq!(response.language, "bash");
        assert_eq!(response.validator, "bash -n");
        assert!(!response.written);
        assert_eq!(response.code, "echo hello");
        assert_eq!(response.requests, 1);
        assert_eq!(response.decisions, 1);
    }

    #[tokio::test]
    async fn invalid_requests_and_aborted_signals_fail_before_calling_provider() {
        let provider = print_hello_provider();
        let cases = vec![
            SynthRequest {
                prompt: "   ".to_owned(),
                language: Some("js".to_owned()),
                ..SynthRequest::default()
            },
            SynthRequest {
                prompt: "Print hello".to_owned(),
                language: Some("unknown".to_owned()),
                ..SynthRequest::default()
            },
            SynthRequest {
                prompt: "Print hello".to_owned(),
                language: Some("js".to_owned()),
                write: true,
                ..SynthRequest::default()
            },
            SynthRequest {
                prompt: "Print hello".to_owned(),
                path: Some("hello.js".to_owned()),
                write: true,
                ..SynthRequest::default()
            },
            SynthRequest {
                prompt: "Print hello".to_owned(),
                language: Some("js".to_owned()),
                max_requests: Some(0),
                ..SynthRequest::default()
            },
            SynthRequest {
                prompt: "Print hello".to_owned(),
                language: Some("js".to_owned()),
                concurrency: Some(99),
                ..SynthRequest::default()
            },
        ];
        for case in cases {
            assert!(
                synthesize(
                    case,
                    Arc::<ScriptedProvider>::clone(&provider),
                    Signal::never()
                )
                .await
                .is_err()
            );
        }
        let controller = AbortController::new();
        controller.abort("cancelled by test");
        assert!(
            synthesize(
                SynthRequest {
                    prompt: "Print \"hello\"".to_owned(),
                    language: Some("js".to_owned()),
                    ..SynthRequest::default()
                },
                Arc::<ScriptedProvider>::clone(&provider),
                controller.signal(),
            )
            .await
            .is_err()
        );
        assert_eq!(provider.calls(), 0);
    }
}
