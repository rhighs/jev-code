use indexmap::IndexSet;
use jev_sdk::{Criteria, Result};
use serde_json::{Value, json};

use crate::decision_context::{
    DECISION_COMPACTION, MAX_DECISION_REQUEST_BYTES, decision_choice_bytes, fit_decision_state,
};
use crate::decisions::{Decisions, State};
use crate::generation::NoteHook;
use crate::pattern::Pattern;
use crate::summary::completion_summary;
use crate::types::ToolRecord;

static TASK_FILES: Pattern =
    Pattern::new(r"[\w./-]+\.(?:py|[cm]?[jt]sx?|sh|json|md|txt|html|css|rs|go|java|rb|c|cpp)\b");
static PYTHON: Pattern = Pattern::new(r"(?i)\bpython\b");
static SCRIPT: Pattern = Pattern::new(r"(?i)\b(?:typescript|javascript)\b");
static SCRIPT_PATH: Pattern = Pattern::new(r"\.[cm]?[jt]sx?$");
static JS_PATH: Pattern = Pattern::new(r"\.[cm]?js$");
static TYPESCRIPT: Pattern = Pattern::new(r"(?i)typescript");
static FENCED: Pattern = Pattern::new(r"```[^\n]*\n((?s:.)*?)```");
static QUOTED: Pattern = Pattern::new(r#"`([^`\n]+)`|"([^"\n]+)""#);
static BACKTICKED: Pattern = Pattern::new(r"`([^`\n]+)`");
static WORDS: Pattern = Pattern::new(r"[\p{L}\p{N}]+");
const IGNORED: &str = "a an the create make write simple program script file python python3 javascript typescript hello-world run it with to verify test and world";

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct Planner<'a> {
    decisions: &'a Decisions,
    state: &'a State,
    field: &'a str,
    prompt: String,
    note: Option<&'a NoteHook>,
}

impl Planner<'_> {
    async fn decide(
        &self,
        phase: &str,
        instruction: &str,
        criteria: &Criteria,
    ) -> Result<Option<String>> {
        let mut input = self.state.clone();
        input.insert(
            "generation".to_owned(),
            json!({ "field": self.field, "phase": phase }),
        );
        let fit = fit_decision_state(
            &input,
            &|candidate| decision_choice_bytes(candidate, instruction, criteria),
            MAX_DECISION_REQUEST_BYTES,
            &DECISION_COMPACTION,
        );
        if fit.over_budget {
            if let Some(note) = self.note {
                let trimmed = if fit.trimmed.is_empty() {
                    "none".to_owned()
                } else {
                    fit.trimmed.join(", ")
                };
                note(format!(
                    "Plan select for {} at {phase} was skipped (size failure): path=plan, bytes={}, cap={}, trimmed keys={trimmed}; falling back to bounded token composition.",
                    self.field, fit.bytes, fit.cap
                ))
                .await?;
            }
            return Ok(None);
        }
        self.decisions
            .choose(&fit.state, instruction, criteria)
            .await
            .map(Some)
    }

    async fn select(&self, candidates: Vec<String>, instruction: &str) -> Result<Option<String>> {
        let unique: Vec<String> = candidates
            .into_iter()
            .filter(|value| !value.contains('\0'))
            .collect::<IndexSet<_>>()
            .into_iter()
            .take(200)
            .collect();
        if unique.is_empty() {
            return Ok(None);
        }
        let mut criteria = Criteria::new();
        criteria.insert("free".to_owned(), "No offered whole-field plan satisfies the task. Compose text from bounded token choices.".to_owned());
        for (index, value) in unique.iter().enumerate() {
            criteria.insert(
                format!("plan_{index}"),
                Value::String(value.clone()).to_string(),
            );
        }
        let request = format!(
            "{instruction}\nTask: {}\nChoose a shared exact text plan only if it satisfies this field.",
            self.prompt
        );
        let selected = self.decide("plan", &request, &criteria).await?;
        Ok(selected
            .and_then(|selected| {
                selected
                    .strip_prefix("plan_")
                    .and_then(|index| index.parse::<usize>().ok())
            })
            .and_then(|index| unique.get(index).cloned()))
    }
}

pub async fn plan_text(
    decisions: &Decisions,
    state: &State,
    field: &str,
    files: &[String],
    note: Option<&NoteHook>,
) -> Result<Option<String>> {
    let task = state.get("task");
    let Some(prompt) = task
        .and_then(|task| task.get("prompt"))
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.is_empty())
    else {
        return Ok(None);
    };
    let updates = task
        .and_then(|task| task.get("updates"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let prompt = std::iter::once(prompt)
        .chain(updates)
        .collect::<Vec<_>>()
        .join("\n");
    let path = state
        .get("argumentsSoFar")
        .and_then(|args| args.get("path"))
        .map(|path| {
            path.as_str()
                .map_or_else(|| path.to_string(), str::to_owned)
        })
        .unwrap_or_default();
    let task_files: Vec<String> = TASK_FILES
        .find_all(&prompt)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let language = if PYTHON.is_match(&prompt) || path.ends_with(".py") {
        Some("python")
    } else if SCRIPT.is_match(&prompt) || SCRIPT_PATH.is_match(&path) {
        Some("javascript")
    } else {
        None
    };
    let action = state.get("action").and_then(Value::as_str);
    let planner = Planner {
        decisions,
        state,
        field,
        prompt: prompt.clone(),
        note,
    };
    match field {
        "cwd" => {
            planner
                .select(
                    vec![".".to_owned()],
                    "Choose the Bash working directory; . means the selected workspace.",
                )
                .await
        }
        "path" => {
            let mut candidates = task_files;
            if action != Some("write_file") {
                if action == Some("list_files") {
                    candidates.push(".".to_owned());
                }
                candidates.extend(files.iter().cloned());
                return planner
                    .select(
                        candidates,
                        "Choose an existing path named by the task or listed in the workspace.",
                    )
                    .await;
            }
            if candidates.is_empty()
                && let Some(language) = language
            {
                {
                    let extension = if language == "python" {
                        "py"
                    } else if TYPESCRIPT.is_match(&prompt) {
                        "ts"
                    } else {
                        "js"
                    };
                    candidates.extend([format!("main.{extension}"), format!("script.{extension}")]);
                }
            }
            if candidates.is_empty() {
                candidates.extend(["main.py", "main.ts", "main.js", "main.sh"].map(str::to_owned));
            }
            planner
                .select(candidates, "Choose a destination path explicitly requested by the user, or a conventional filename for a new standalone program.")
                .await
        }
        "content" => {
            let code: Vec<String> = FENCED
                .first_group(&prompt)
                .into_iter()
                .map(str::to_owned)
                .collect();
            let literals: Vec<String> = QUOTED
                .first_group(&prompt)
                .into_iter()
                .map(str::to_owned)
                .filter(|value| !task_files.contains(value))
                .collect();
            let supplied = code.into_iter().chain(literals.iter().cloned()).collect();
            if let Some(literal) = planner
                .select(supplied, "Select exact file contents only if the task explicitly supplies those contents. Do not mistake a signature, example output or incidental quoted text for a complete program.")
                .await?
            {
                return Ok(Some(literal));
            }
            let Some(language) = language else {
                return Ok(None);
            };
            let criteria: Criteria = [
                ("print", "Only a simple standalone literal-message print program is required."),
                ("free", "Other source, logic, functions or behavior is required; compose the required source."),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
            let form = planner
                .decide("plan_form", &format!("For this file, does the task require only a standalone program that prints a literal message, or more complex code? Task: {prompt}"), &criteria)
                .await?;
            if form.as_deref() != Some("print") {
                return Ok(None);
            }
            let ignored: Vec<&str> = IGNORED.split(' ').collect();
            let words: Vec<&str> = WORDS.find_all(&prompt);
            let mut phrases = Vec::new();
            for start in 0..words.len() {
                if ignored.contains(&words[start].to_lowercase().as_str()) {
                    continue;
                }
                for count in 1..=4.min(words.len() - start) {
                    let phrase_words = &words[start..start + count];
                    let phrase = phrase_words.join(" ");
                    let capital = capitalize(&phrase);
                    phrases.extend([phrase, capital.clone(), format!("{capital}!")]);
                    if count > 1 {
                        phrases.push(format!(
                            "{}, {}!",
                            capitalize(phrase_words[0]),
                            phrase_words[1..].join(" ")
                        ));
                    }
                }
            }
            let message = planner
                .select(literals.into_iter().chain(phrases).collect(), "Select the literal message the program must print. Prefer an explicitly specified message; otherwise use a conventional rendering of the requested phrase.")
                .await?;
            Ok(message.map(|message| {
                let literal = Value::String(message).to_string();
                if language == "python" {
                    format!("print({literal})\n")
                } else {
                    format!("console.log({literal});\n")
                }
            }))
        }
        "command" => {
            let recent: Vec<ToolRecord> = state
                .get("recent")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|record| serde_json::from_value(record.clone()).ok())
                .collect();
            let written = recent
                .iter()
                .filter(|record| record.result.ok && record.tool == "write_file")
                .filter_map(|record| {
                    record
                        .args
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let files: IndexSet<String> = task_files.into_iter().chain(written).collect();
            let mut commands: Vec<String> = BACKTICKED
                .first_group(&prompt)
                .into_iter()
                .map(str::to_owned)
                .collect();
            for file in &files {
                if file.ends_with(".py") {
                    commands.push(format!("python3 {}", quote(file)));
                }
                if JS_PATH.is_match(file) {
                    commands.push(format!("node {}", quote(file)));
                }
                if file.ends_with(".ts") {
                    commands.push(format!("node --experimental-strip-types {}", quote(file)));
                }
                if file.ends_with(".sh") {
                    commands.push(format!("bash {}", quote(file)));
                }
            }
            planner
                .select(commands, "Select the exact requested command or an actual verification command for a file just created. Do not select a filename or code snippet as a shell command.")
                .await
        }
        "summary" => {
            let recent: Vec<ToolRecord> = state
                .get("recent")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|record| serde_json::from_value(record.clone()).ok())
                .collect();
            if recent.is_empty() {
                return Ok(None);
            }
            planner
                .select(
                    vec![completion_summary(&recent)],
                    "Choose a factual summary based on observed tool results.",
                )
                .await
        }
        _ => Ok(None),
    }
}
