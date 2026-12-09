use indexmap::IndexSet;
use serde_json::{Value, json};

use crate::client;
use crate::decision_context::utf16_prefix;
use crate::decisions::{Criteria, Decisions, State, json_bytes};
use crate::error::{Error, Result};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::grid::{MAX_GRID_REQUEST_BYTES, compact_context, grid_cursor, with_generation};
use crate::pattern::Pattern;
use crate::types::{Decoder, TextChange, TextProgress};

static QUOTED: Pattern = Pattern::new(r#"`([^`]+)`|"([^"\n]+)"|'([^'\n]+)'"#);
static SPANS: Pattern = Pattern::new(r"[\p{L}\p{N}_./-]+(?:\s+[\p{L}\p{N}_./-]+){0,3}");
static ATOMS: Pattern = Pattern::new(r"[\p{L}\p{N}_./-]+");

const PATH_DOMAIN: [&str; 19] = [
    "main.py",
    "main.ts",
    "main.js",
    "main.txt",
    "README.md",
    "./",
    "src/",
    "test/",
    ".py",
    ".ts",
    ".js",
    ".mjs",
    ".txt",
    ".json",
    ".md",
    "/",
    ".",
    "_",
    "-",
];
const COMMAND_DOMAIN: [&str; 19] = [
    "python3 ",
    "node ",
    "pnpm test",
    "pnpm run build",
    "pnpm run typecheck",
    "pytest",
    "python3 -m py_compile ",
    "printf ",
    "cat ",
    "test ",
    " && ",
    " | ",
    "'",
    "\"",
    "$(cat ",
    ")",
    " = ",
    "wc -c < ",
    "./",
];

fn progress(step: u64, text: &str) -> TextProgress {
    TextProgress {
        decoder: Decoder::Choice,
        step,
        cursor: grid_cursor(text),
        grid: None,
        bytes: Some(u64::try_from(text.len()).unwrap_or(u64::MAX)),
        ast: None,
    }
}

#[must_use]
pub fn structured_tokens(state: &State, field: &str, fragments: &[String]) -> Vec<String> {
    let task = state
        .get("task")
        .map_or_else(|| "{}".to_owned(), Value::to_string);
    let joined = std::iter::once(task)
        .chain(fragments.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    let raw = utf16_prefix(&joined, 24_000);
    let quoted = QUOTED.first_group(raw);
    let domain: &[&str] = match field {
        "path" | "cwd" => &PATH_DOMAIN,
        "command" => &COMMAND_DOMAIN,
        _ => &[],
    };
    let mut values: IndexSet<String> = domain
        .iter()
        .map(|value| (*value).to_owned())
        .chain(quoted.into_iter().map(str::to_owned))
        .chain(SPANS.find_all(raw).into_iter().map(str::to_owned))
        .chain(ATOMS.find_all(raw).into_iter().map(str::to_owned))
        .filter(|value| !value.is_empty() && !value.contains('\0'))
        .take(145)
        .collect();
    for code in 32_u8..=126 {
        values.insert(char::from(code).to_string());
    }
    for whitespace in ["\n", "\t", "\r"] {
        values.insert(whitespace.to_owned());
    }
    values.into_iter().collect()
}

pub async fn generate_structured_text(
    decisions: &Decisions,
    state: &State,
    field: &str,
    description: &str,
    options: &GenerateOptions,
) -> Result<String> {
    let context = compact_context(state);
    let tokens = structured_tokens(state, field, &options.fragments);
    let limit = match field {
        "path" | "cwd" => 32,
        "command" => 96,
        _ => 128,
    };
    let max_tokens = options.max_steps.min(limit);
    let mut text = String::new();
    for step in 1..=max_tokens {
        let mut criteria: Criteria = tokens
            .iter()
            .enumerate()
            .filter(|(_, value)| value.chars().count() == 1 || !text.ends_with(value.as_str()))
            .map(|(index, value)| {
                (
                    format!("token_{index}"),
                    Value::String(value.clone()).to_string(),
                )
            })
            .collect();
        if !text.is_empty() || options.allow_empty {
            criteria.insert(
                "END".to_owned(),
                "The complete field satisfies the task. Finish it now.".to_owned(),
            );
        }
        let input = with_generation(
            &context,
            json!({ "field": field, "phase": "tokens", "draft": text, "remainingTokens": max_tokens - step }),
        );
        let instruction = format!(
            "Construct the exact {field}: {description}. Choose the longest useful next span. Prefer existing paths, task literals and conventional filenames. Do not repeat text. END only when the complete value satisfies the objective. Current value: {}.",
            Value::String(text.clone())
        );
        if json_bytes(
            &json!({ "state": input, "questions": { "selection": client::choice_question(&instruction, &criteria) } }),
        ) > MAX_GRID_REQUEST_BYTES
        {
            return Err(Error::limit(format!(
                "Structured {field} context exceeds the safe request budget."
            )));
        }
        let selected = decisions.choose(&input, &instruction, &criteria).await?;
        let step = u64::try_from(step).unwrap_or(u64::MAX);
        if selected == "END" {
            options
                .emit(TextUpdate {
                    field: field.to_owned(),
                    value: text.clone(),
                    done: true,
                    change: Some(TextChange::Replace {
                        replace: text.clone(),
                    }),
                    progress: Some(progress(step, &text)),
                })
                .await?;
            return Ok(text);
        }
        let token = selected
            .strip_prefix("token_")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| tokens.get(index))
            .ok_or_else(|| Error::invalid(format!("Unknown token {selected}.")))?;
        text.push_str(token);
        if text.len() > options.max_bytes {
            return Err(Error::limit(format!("{field} exceeds its byte limit.")));
        }
        if matches!(field, "path" | "cwd") && text.chars().any(|ch| ch.is_ascii_control()) {
            return Err(Error::limit("Generated path contains control characters."));
        }
        options
            .emit(TextUpdate {
                field: field.to_owned(),
                value: text.clone(),
                done: false,
                change: Some(TextChange::Replace {
                    replace: text.clone(),
                }),
                progress: Some(progress(step, &text)),
            })
            .await?;
    }
    Err(Error::limit(format!(
        "Structured {field} exhausted {max_tokens} token productions; incomplete text was not executed."
    )))
}
