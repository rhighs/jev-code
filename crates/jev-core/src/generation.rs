use std::sync::{Arc, OnceLock};

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use indexmap::IndexMap;
use jev_sdk::{AbortController, Criteria, Error, Result};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::{Value, json};

use crate::ast_adapters::{AstAdapter, AstRegistry};
use crate::bash_ast;
use crate::decision_context;
use crate::decisions::{self, Decisions, State, WaveQuestionSpec, WaveRequest};
use crate::grid::{self, SyntaxIssue};
use crate::pattern::Pattern;
use crate::python_ast;
use crate::run_context::{self, RunContext};
use crate::structured_text;
use crate::text_plan;
use crate::types::{self, Decoder, Field, FieldKind, Fields, TextChange, TextProgress, ToolArgs};

pub type NoteHook = Arc<dyn Fn(String) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type TextHook = Arc<dyn Fn(TextUpdate) -> BoxFuture<'static, Result<()>> + Send + Sync>;

static SCRIPT_PATH: Pattern = Pattern::new(r"\.[cm]?[jt]sx?$");

#[derive(Clone, Debug, PartialEq)]
pub struct TextUpdate {
    pub field: String,
    pub value: String,
    pub done: bool,
    pub change: Option<TextChange>,
    pub progress: Option<TextProgress>,
}

#[derive(Clone, Default)]
pub struct GenerateOptions {
    pub max_steps: usize,
    pub max_bytes: usize,
    pub allow_empty: bool,
    pub fragments: Vec<String>,
    pub ast_registry: Option<Arc<AstRegistry>>,
    pub experimental_grid: bool,
    pub grid_batch_size: Option<usize>,
    pub concurrency: Option<usize>,
    pub search_width: Option<usize>,
    pub context: Option<RunContext>,
    pub note: Option<NoteHook>,
    pub on_text: Option<TextHook>,
}

impl GenerateOptions {
    pub async fn emit(&self, update: TextUpdate) -> Result<()> {
        match &self.on_text {
            Some(on_text) => on_text(update).await,
            None => Ok(()),
        }
    }

    pub async fn note(&self, message: String) -> Result<()> {
        match &self.note {
            Some(note) => note(message).await,
            None => Ok(()),
        }
    }
}

#[must_use]
pub fn is_script_path(path: &str) -> bool {
    SCRIPT_PATH.is_match(path)
}

#[must_use]
pub fn script_diagnostics(path: &str, text: &str) -> Vec<SyntaxIssue> {
    let Ok(source_type) = SourceType::from_path(path) else {
        return Vec::new();
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    parsed
        .errors
        .iter()
        .take(5)
        .map(|error| SyntaxIssue {
            message: error.message.to_string(),
            offset: error
                .labels
                .as_ref()
                .and_then(|labels| labels.first())
                .map_or(text.len(), |label| label.offset()),
        })
        .collect()
}

#[must_use]
pub fn syntax_feedback(state: &State, field: &str, text: &str) -> Vec<SyntaxIssue> {
    let path = state
        .get("argumentsSoFar")
        .and_then(|args| args.get("path"))
        .and_then(Value::as_str);
    match path {
        Some(path) if field == "content" && is_script_path(path) && !text.is_empty() => {
            script_diagnostics(path, text)
        }
        _ => Vec::new(),
    }
}

type FieldValues = Vec<(String, Value)>;

static RAW_NUMBER: Pattern = Pattern::new(r"-?\d+(?:\.\d+)?");
static NUMERIC_TEXT: Pattern = Pattern::new(r"^-?\d+(?:\.\d+)?$");
static DEFAULT_ASTS: OnceLock<Arc<AstRegistry>> = OnceLock::new();

fn registry(options: &GenerateOptions) -> &AstRegistry {
    options
        .ast_registry
        .as_deref()
        .unwrap_or_else(|| DEFAULT_ASTS.get_or_init(|| Arc::new(AstRegistry::default())))
}

#[must_use]
pub fn fragments_from(texts: &[String]) -> Vec<String> {
    texts
        .iter()
        .map(|text| decision_context::utf16_prefix(text, 8000).to_owned())
        .collect()
}

fn repair_diagnostics(adapter: &AstAdapter, state: &State, source: &str) -> Vec<SyntaxIssue> {
    if adapter.id != "javascript" && adapter.id != "typescript" {
        return Vec::new();
    }
    let path = state
        .get("argumentsSoFar")
        .and_then(|args| args.get("path"))
        .and_then(Value::as_str)
        .filter(|path| is_script_path(path))
        .unwrap_or(if adapter.id == "typescript" {
            "main.ts"
        } else {
            "main.js"
        });
    script_diagnostics(path, source)
}

fn unfinished(options: &GenerateOptions) -> GenerateOptions {
    let mut forwarded = options.clone();
    forwarded.on_text = options.on_text.as_ref().map(|hook| {
        let hook = Arc::clone(hook);
        Arc::new(
            move |update: TextUpdate| -> BoxFuture<'static, Result<()>> {
                let hook = Arc::clone(&hook);
                Box::pin(async move {
                    if !update.done {
                        hook(update).await?;
                    }
                    Ok(())
                })
            },
        ) as TextHook
    });
    forwarded
}

async fn completed(
    options: &GenerateOptions,
    field: &str,
    value: &str,
    decoder: Decoder,
    step: u64,
) -> Result<()> {
    options
        .emit(TextUpdate {
            field: field.to_owned(),
            value: value.to_owned(),
            done: true,
            change: Some(TextChange::Replace {
                replace: value.to_owned(),
            }),
            progress: Some(TextProgress {
                decoder,
                step,
                cursor: grid::grid_cursor(value),
                bytes: Some(u64::try_from(value.len()).unwrap_or(u64::MAX)),
                grid: None,
                ast: None,
            }),
        })
        .await
}

async fn adapter_attempt(
    adapter: &AstAdapter,
    decisions: &Decisions,
    state: &State,
    field: &str,
    options: &GenerateOptions,
) -> Result<(String, Option<Error>)> {
    let source = (adapter.generate)(decisions, state, field, options).await?;
    decisions.throw_if_aborted()?;
    if (source.is_empty() && !options.allow_empty) || source.len() > options.max_bytes {
        return Err(Error::limit(format!(
            "AST adapter {} returned source outside its byte/size constraints.",
            adapter.id
        )));
    }
    let validation = (adapter.validate)(
        &source,
        decisions.signal(),
        options
            .context
            .as_ref()
            .unwrap_or_else(|| decisions.run_context()),
    )
    .await;
    decisions.throw_if_aborted()?;
    Ok((source, validation.err()))
}

pub async fn generate_text(
    decisions: &Decisions,
    state: &State,
    field: &str,
    description: &str,
    options: &GenerateOptions,
) -> Result<String> {
    if field == "command" && !options.experimental_grid {
        return bash_ast::generate_bash_ast(decisions, state, field, options).await;
    }
    let registry = registry(options);
    if field == "files" && state.get("action").and_then(Value::as_str) == Some("write_files") {
        let adapter = registry
            .resolve(state)
            .into_iter()
            .chain(registry.list())
            .find(|adapter| adapter.project.is_some())
            .ok_or_else(|| Error::failed("No AST adapter can generate a multi-file project."))?;
        let project = adapter
            .project
            .as_ref()
            .ok_or_else(|| Error::failed("No AST adapter can generate a multi-file project."))?;
        let manifest = (project.generate)(decisions, state, field, &unfinished(options)).await?;
        decisions.throw_if_aborted()?;
        if manifest.len() > options.max_bytes {
            return Err(Error::limit(format!(
                "AST adapter {} returned a project outside its size constraints.",
                adapter.id
            )));
        }
        (project.validate)(
            &python_ast::parse_manifest(&manifest)?,
            decisions.signal(),
            options
                .context
                .as_ref()
                .unwrap_or_else(|| decisions.run_context()),
        )
        .await?;
        decisions.throw_if_aborted()?;
        completed(options, field, &manifest, Decoder::Ast, 0).await?;
        return Ok(manifest);
    }
    if let Some(adapter) = (field == "content")
        .then(|| registry.resolve(state))
        .flatten()
    {
        let forwarded = unfinished(options);
        let (source, failure) =
            adapter_attempt(&adapter, decisions, state, field, &forwarded).await?;
        let accepted = if let Some(failure) = failure {
            decisions.throw_if_aborted()?;
            let syntax = repair_diagnostics(&adapter, state, &source);
            let Some(first) = syntax.first() else {
                return Err(failure);
            };
            options.note(format!("JS/TS validation failed ({}); retrying once with the failing construct narrowed.", decision_context::utf16_prefix(&first.message, 200))).await?;
            let mut retry = state.clone();
            let mut generation = state
                .get("generation")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            generation.insert("field".to_owned(), json!(field));
            generation.insert("syntax".to_owned(), json!(syntax));
            generation.insert("reason".to_owned(), json!(failure.to_string()));
            retry.insert("generation".to_owned(), Value::Object(generation));
            let (source, failure) =
                adapter_attempt(&adapter, decisions, &retry, field, &forwarded).await?;
            if let Some(failure) = failure {
                let message = format!(
                    "AST adapter {} source failed validation after one narrowed retry: {failure}",
                    adapter.id
                );
                return Err(failure.with_message(message));
            }
            source
        } else {
            source
        };
        completed(options, field, &accepted, Decoder::Ast, 0).await?;
        return Ok(accepted);
    }
    let files = state
        .get("workspace")
        .and_then(|workspace| workspace.get("files"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(plan) = text_plan::plan_text(
        decisions,
        &grid::compact_context(state),
        field,
        &files,
        options.note.as_ref(),
    )
    .await?
        && syntax_feedback(state, field, &plan).is_empty()
    {
        if (plan.is_empty() && !options.allow_empty) || plan.len() > options.max_bytes {
            return Err(Error::limit(format!(
                "{field} selected text violates its size constraints."
            )));
        }
        completed(options, field, &plan, Decoder::Choice, 1).await?;
        return Ok(plan);
    }
    if options.experimental_grid {
        grid::generate_scored_grid(
            decisions,
            state,
            field,
            description,
            options,
            &syntax_feedback,
        )
        .await
    } else {
        structured_text::generate_structured_text(decisions, state, field, description, options)
            .await
    }
}

fn field_input(state: &State, fields: &Fields, name: Option<&str>) -> Result<State> {
    let mut input = state.clone();
    input.insert("argumentFields".to_owned(), serde_json::to_value(fields)?);
    if let Some(name) = name {
        input.insert("field".to_owned(), json!(name));
    }
    Ok(input)
}

fn fitted_field_input(
    state: &State,
    fields: &Fields,
    name: &str,
    instruction: &str,
    criteria: &Criteria,
) -> Result<State> {
    let fit = decision_context::fit_decision_state(
        &field_input(state, fields, Some(name))?,
        &|candidate| decision_context::decision_choice_bytes(candidate, instruction, criteria),
        decision_context::MAX_DECISION_REQUEST_BYTES,
        &decision_context::DECISION_COMPACTION,
    );
    if fit.over_budget {
        return Err(Error::limit(format!(
            "Field decision size failure: path=field, field={name}, bytes={}, cap={}, trimmed keys={}; the request was not sent.",
            fit.bytes,
            fit.cap,
            fit.trimmed_list()
        )));
    }
    Ok(fit.state)
}

fn boolean_criteria() -> Criteria {
    [
        ("true".to_owned(), "Yes.".to_owned()),
        ("false".to_owned(), "No.".to_owned()),
    ]
    .into_iter()
    .collect()
}

async fn single_field(
    decisions: &Decisions,
    state: &State,
    fields: &Fields,
    name: &str,
    field: &Field,
    options: &GenerateOptions,
    raw_numbers: &[f64],
) -> Result<FieldValues> {
    let value = match &field.kind {
        FieldKind::Boolean | FieldKind::Enum { .. } => {
            let criteria = match &field.kind {
                FieldKind::Enum { choices } => choices.clone(),
                _ => boolean_criteria(),
            };
            let input = fitted_field_input(state, fields, name, &field.description, &criteria)?;
            let choice = decisions
                .choose_retry(
                    &input,
                    &field.description,
                    &criteria,
                    Some(decision_context::compact_retry_state),
                )
                .await?;
            if matches!(field.kind, FieldKind::Boolean) {
                json!(choice == "true")
            } else {
                json!(choice)
            }
        }
        FieldKind::Number { min, max, default } => {
            let mut numbers = Vec::new();
            for number in default
                .iter()
                .chain(min)
                .chain(max)
                .copied()
                .chain([
                    0.0, 1.0, 2.0, 5.0, 10.0, 100.0, 1000.0, 8000.0, 30_000.0, 60_000.0,
                ])
                .chain(raw_numbers.iter().copied())
            {
                if number.is_finite()
                    && min.is_none_or(|min| number >= min)
                    && max.is_none_or(|max| number <= max)
                    && !numbers.contains(&number)
                {
                    numbers.push(number);
                }
            }
            let mut criteria = Criteria::new();
            criteria.insert(
                "custom".to_owned(),
                "Construct another numeric value using bounded token choices.".to_owned(),
            );
            if let Some(default) = default {
                criteria.insert(
                    "default".to_owned(),
                    format!("Use the documented default value {}.", types::num(*default)),
                );
            }
            for number in numbers {
                let number = types::num(number).to_string();
                criteria.insert(format!("number_{number}"), format!("Use {number}."));
            }
            let instruction = format!(
                "{} Use the default unless the task needs another value.",
                field.description
            );
            let input = fitted_field_input(state, fields, name, &instruction, &criteria)?;
            let selected = decisions
                .choose_retry(
                    &input,
                    &instruction,
                    &criteria,
                    Some(decision_context::compact_retry_state),
                )
                .await?;
            let number = match selected.as_str() {
                "default" => {
                    default.ok_or_else(|| Error::failed(format!("{name} has no default value.")))?
                }
                "custom" => {
                    let options = GenerateOptions {
                        max_bytes: 32,
                        allow_empty: false,
                        ..options.clone()
                    };
                    let text = generate_text(decisions, &input, name, &field.description, &options)
                        .await?;
                    if !NUMERIC_TEXT.is_match(&text) {
                        return Err(Error::failed(format!("{name} must be a number.")));
                    }
                    text.parse::<f64>()
                        .map_err(|_| Error::failed(format!("{name} must be a number.")))?
                }
                _ => selected
                    .strip_prefix("number_")
                    .and_then(|number| number.parse::<f64>().ok())
                    .ok_or_else(|| Error::failed(format!("{name} must be a number.")))?,
            };
            if !number.is_finite()
                || min.is_some_and(|min| number < min)
                || max.is_some_and(|max| number > max)
            {
                return Err(Error::failed(format!(
                    "{name} is outside its permitted range."
                )));
            }
            types::num(number)
        }
        FieldKind::String {
            allow_empty,
            max_bytes,
        } => {
            let input = field_input(state, fields, Some(name))?;
            let options = GenerateOptions {
                max_bytes: max_bytes.unwrap_or(256_000),
                allow_empty: allow_empty.unwrap_or(false),
                ..options.clone()
            };
            json!(generate_text(decisions, &input, name, &field.description, &options).await?)
        }
    };
    Ok(vec![(name.to_owned(), value)])
}

async fn field_wave(
    decisions: &Decisions,
    state: &State,
    fields: &Fields,
    entries: &[(&String, &Field)],
    options: &GenerateOptions,
) -> Result<FieldValues> {
    let questions: IndexMap<String, WaveQuestionSpec> = entries
        .iter()
        .map(|(name, field)| {
            let criteria = match &field.kind {
                FieldKind::Enum { choices } => choices.clone(),
                _ => boolean_criteria(),
            };
            (
                (*name).clone(),
                WaveQuestionSpec {
                    instruction: field.description.clone(),
                    criteria,
                    identity: types::DecisionIdentity {
                        field: Some((*name).clone()),
                        ..types::DecisionIdentity::default()
                    },
                    ..WaveQuestionSpec::default()
                },
            )
        })
        .collect();
    let fit = decision_context::fit_decision_state(
        &field_input(state, fields, None)?,
        &|candidate| decisions::wave_request_bytes(candidate, &questions),
        decision_context::MAX_DECISION_REQUEST_BYTES,
        &decision_context::DECISION_COMPACTION,
    );
    if fit.over_budget {
        let names = entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::limit(format!(
            "Field decision size failure: path=field, fields={names}, bytes={}, cap={}, trimmed keys={}; the request was not sent.",
            fit.bytes,
            fit.cap,
            fit.trimmed_list()
        )));
    }
    let note = options.note.clone();
    let request = WaveRequest {
        scope: run_context::attempt_scope("field", None, None, None),
        retry_state: Some(decision_context::compact_retry_state),
        on_skip: Some(Arc::new(move |question, detail| {
            let note = note.clone();
            Box::pin(async move {
                if let Some(note) = note {
                    note(format!("Wave question {question} was skipped after a provider rejection and asked singly ({detail}).")).await?;
                }
                Ok(())
            })
        })),
        ..WaveRequest::default()
    };
    let answers = decisions
        .choose_wave(&fit.state, &questions, &request)
        .await?;
    entries
        .iter()
        .map(|(name, field)| {
            let choice = &answers
                .get(*name)
                .ok_or_else(|| Error::failed(format!("Missing field wave answer: {name}")))?
                .choice;
            Ok((
                (*name).clone(),
                if matches!(field.kind, FieldKind::Boolean) {
                    json!(choice == "true")
                } else {
                    json!(choice)
                },
            ))
        })
        .collect()
}

pub async fn generate_arguments(
    decisions: &Decisions,
    state: &State,
    fields: &Fields,
    options: &GenerateOptions,
) -> Result<ToolArgs> {
    let controller = AbortController::new();
    let scoped = decisions.fork(&controller.signal());
    let raw = Value::Object(state.clone()).to_string();
    let raw_numbers = RAW_NUMBER
        .find_all(&raw)
        .into_iter()
        .take(100)
        .filter_map(|number| number.parse::<f64>().ok())
        .collect::<Vec<_>>();
    let wave_fields = fields
        .iter()
        .filter(|(_, field)| matches!(field.kind, FieldKind::Boolean | FieldKind::Enum { .. }))
        .collect::<Vec<_>>();
    let wave = wave_fields.len() >= 2;
    let mut tasks: FuturesUnordered<BoxFuture<'_, Result<FieldValues>>> = FuturesUnordered::new();
    if wave {
        tasks.push(Box::pin(field_wave(
            &scoped,
            state,
            fields,
            &wave_fields,
            options,
        )));
    }
    for (name, field) in fields {
        if !wave || !matches!(field.kind, FieldKind::Boolean | FieldKind::Enum { .. }) {
            tasks.push(Box::pin(single_field(
                &scoped,
                state,
                fields,
                name,
                field,
                options,
                &raw_numbers,
            )));
        }
    }
    let mut args = ToolArgs::new();
    let mut failure = None;
    while let Some(outcome) = tasks.next().await {
        match outcome {
            Ok(values) => args.extend(values),
            Err(error) if failure.is_none() => {
                controller.abort(error.to_string());
                failure = Some(error);
            }
            Err(_) => {}
        }
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    let routed = registry(options).resolve(&State::from_iter([(
        "argumentsSoFar".to_owned(),
        json!(args),
    )]));
    let initial = registry(options).resolve(state);
    if let Some(content) = args.get("content").and_then(Value::as_str)
        && let Some(field) = fields.get("content")
        && let FieldKind::String {
            allow_empty,
            max_bytes,
        } = field.kind
    {
        let mut routed_state = state.clone();
        routed_state.insert("argumentsSoFar".to_owned(), json!(args));
        if (args.get("path").is_some_and(Value::is_string)
            && routed.as_ref().map(|adapter| &adapter.id)
                != initial.as_ref().map(|adapter| &adapter.id))
            || !syntax_feedback(&routed_state, "content", content).is_empty()
        {
            let options = GenerateOptions {
                max_bytes: max_bytes.unwrap_or(256_000),
                allow_empty: allow_empty.unwrap_or(false),
                ..options.clone()
            };
            let content = generate_text(
                decisions,
                &routed_state,
                "content",
                &field.description,
                &options,
            )
            .await?;
            args.insert("content".to_owned(), json!(content));
        }
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_are_individually_bounded_and_keep_whitespace() {
        assert!(fragments_from(&[]).is_empty());
        let fragments = fragments_from(&[
            "\t a\r\n".to_owned(),
            "x".repeat(9000),
            "\u{1f30d}".repeat(5000),
        ]);
        assert_eq!(fragments[0], "\t a\r\n");
        assert_eq!(fragments[1].len(), 8000);
        assert_eq!(fragments[2].encode_utf16().count(), 8000);
    }
}
