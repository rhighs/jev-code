use std::collections::HashMap;
use std::iter::once;
use std::sync::{Mutex, PoisonError};

use futures_util::future::join_all;
use indexmap::{IndexMap, IndexSet};
use jev_sdk::{AbortController, Criteria, Error, Result};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::decision_context::{clip_text, utf16_prefix};
use crate::decisions::{Decisions, State, json_bytes};
use crate::generation::{GenerateOptions, TextUpdate};
use crate::types::{
    Decoder, GridChange, GridCursor, GridProgress, ScoredCell, TextChange, TextProgress, text_of,
};

pub const MAX_GRID_REQUEST_BYTES: usize = 24_000;
const MAX_CELLS: usize = 65_536;
const CAPACITIES: [usize; 14] = [
    8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536,
];
const SPECIAL_CHARACTERS: [(char, &str, &str); 7] = [
    ('"', "DOUBLE_QUOTE", "a double quotation mark (ASCII 34)"),
    ('\'', "SINGLE_QUOTE", "a single quotation mark (ASCII 39)"),
    ('\\', "BACKSLASH", "a backslash (ASCII 92)"),
    (' ', "SPACE", "one space"),
    ('\n', "NEWLINE", "one newline"),
    ('\t', "TAB", "one tab"),
    ('\r', "CARRIAGE_RETURN", "one carriage return"),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CharacterSymbol {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SyntaxIssue {
    pub message: String,
    pub offset: usize,
}

pub type SyntaxChecker = dyn Fn(&State, &str, &str) -> Vec<SyntaxIssue> + Send + Sync;

fn special(value: &str) -> Option<(char, &'static str, &'static str)> {
    let mut chars = value.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    SPECIAL_CHARACTERS
        .into_iter()
        .find(|(special, _, _)| *special == ch)
}

#[must_use]
pub fn describe_character(value: &str) -> String {
    special(value).map_or_else(
        || format!("the character {value}"),
        |(_, _, description)| description.to_owned(),
    )
}

#[must_use]
pub fn character_alphabet(texts: &[String]) -> Vec<CharacterSymbol> {
    let mut values: IndexMap<String, String> = IndexMap::new();
    for code in 33_u8..=126 {
        let value = char::from(code).to_string();
        let key = special(&value).map_or_else(|| value.clone(), |(_, key, _)| key.to_owned());
        values.insert(key, value);
    }
    for (key, value) in [
        ("SPACE", " "),
        ("NEWLINE", "\n"),
        ("TAB", "\t"),
        ("CARRIAGE_RETURN", "\r"),
    ] {
        values.insert(key.to_owned(), value.to_owned());
    }
    'scan: for text in texts {
        for ch in text.chars() {
            if values.len() >= 245 {
                break 'scan;
            }
            if u32::from(ch) >= 128 {
                values.insert(ch.to_string(), ch.to_string());
            }
        }
    }
    values
        .into_iter()
        .map(|(key, value)| CharacterSymbol { key, value })
        .chain(once(CharacterSymbol {
            key: "END".to_owned(),
            value: String::new(),
        }))
        .collect()
}

#[must_use]
pub fn grid_cursor(text: &str) -> GridCursor {
    let (mut row, mut column, mut offset) = (0, 0, 0);
    for ch in text.chars() {
        offset += 1;
        if ch == '\n' {
            row += 1;
            column = 0;
        } else {
            column += 1;
        }
    }
    GridCursor {
        row,
        column,
        offset,
    }
}

fn defined(pairs: Vec<(&str, Option<Value>)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value)))
            .collect(),
    )
}

fn clip_object(value: Option<&Value>, limit: usize) -> Value {
    Value::Object(
        value
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| (key.clone(), clip_text(value, limit)))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

#[must_use]
pub fn compact_context(state: &State) -> State {
    let mut context = State::new();
    for key in ["task", "action", "field"] {
        if let Some(value) = state.get(key) {
            context.insert(key.to_owned(), value.clone());
        }
    }
    context.insert(
        "argumentsSoFar".to_owned(),
        clip_object(state.get("argumentsSoFar"), 2048),
    );
    let fields: Map<String, Value> = state
        .get("argumentFields")
        .and_then(Value::as_object)
        .map(|fields| {
            fields
                .iter()
                .map(|(key, field)| {
                    let shape = defined(vec![
                        ("type", field.get("type").cloned()),
                        (
                            "description",
                            field.get("description").map(|text| clip_text(text, 500)),
                        ),
                    ]);
                    (key.clone(), shape)
                })
                .collect()
        })
        .unwrap_or_default();
    context.insert("argumentFields".to_owned(), Value::Object(fields));
    if let Some(plan) = state.get("plan") {
        context.insert("plan".to_owned(), clip_text(plan, 1000));
    }
    let recent: Vec<Value> = state
        .get("recent")
        .and_then(Value::as_array)
        .map(|records| {
            records[records.len().saturating_sub(2)..]
                .iter()
                .map(|record| {
                    let result = record.get("result");
                    let field = |key: &str| result.and_then(|result| result.get(key));
                    defined(vec![
                        ("turn", record.get("turn").cloned()),
                        ("tool", record.get("tool").cloned()),
                        ("args", Some(clip_object(record.get("args"), 2048))),
                        (
                            "result",
                            Some(defined(vec![
                                ("ok", field("ok").cloned()),
                                (
                                    "output",
                                    field("output").map(|output| clip_text(output, 1000)),
                                ),
                                (
                                    "data",
                                    Some(defined(vec![(
                                        "exitCode",
                                        field("data")
                                            .and_then(|data| data.get("exitCode"))
                                            .cloned(),
                                    )])),
                                ),
                            ])),
                        ),
                    ])
                })
                .collect()
        })
        .unwrap_or_default();
    context.insert("recent".to_owned(), Value::Array(recent));
    context
}

#[must_use]
pub fn with_generation(context: &State, generation: Value) -> State {
    let mut state = context.clone();
    state.insert("generation".to_owned(), generation);
    state
}

#[must_use]
pub fn choice_question(instructions: &str, criteria: &Criteria) -> Value {
    json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
}

fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

struct GridState {
    cells: Vec<Option<String>>,
    completed: usize,
    bytes: usize,
}

struct Round<'a> {
    field: &'a str,
    rows: usize,
    columns: usize,
    round: u64,
    capacity: usize,
}

impl Round<'_> {
    fn progress(&self, completed: usize) -> GridProgress {
        GridProgress {
            rows: count(self.rows),
            columns: count(self.columns),
            round: self.round,
            completed: count(completed),
            total: count(self.capacity),
        }
    }

    fn text_progress(&self, completed: usize, bytes: usize) -> TextProgress {
        TextProgress {
            decoder: Decoder::Grid,
            step: self.round,
            cursor: GridCursor {
                row: 0,
                column: 0,
                offset: 0,
            },
            grid: Some(self.progress(completed)),
            bytes: Some(count(bytes)),
            ast: None,
        }
    }

    fn update(&self, completed: usize, bytes: usize, cells: Vec<ScoredCell>) -> TextUpdate {
        TextUpdate {
            field: self.field.to_owned(),
            value: String::new(),
            done: false,
            change: Some(TextChange::Grid {
                grid: GridChange {
                    progress: self.progress(completed),
                    cells,
                },
            }),
            progress: Some(self.text_progress(completed, bytes)),
        }
    }
}

fn single(key: &str, value: Value) -> Value {
    let mut object = Map::new();
    object.insert(key.to_owned(), value);
    Value::Object(object)
}

pub async fn generate_scored_grid(
    decisions: &Decisions,
    state: &State,
    field: &str,
    description: &str,
    options: &GenerateOptions,
    syntax_feedback: &SyntaxChecker,
) -> Result<String> {
    let batch_size = options.grid_batch_size.unwrap_or(8);
    let concurrency = options.concurrency.unwrap_or(4);
    if !(1..=128).contains(&batch_size) {
        return Err(Error::failed("gridBatchSize must be 1-128."));
    }
    if !(1..=16).contains(&concurrency) {
        return Err(Error::failed("concurrency must be 1-16."));
    }
    let max_cells = options.max_steps.min(options.max_bytes + 1).min(MAX_CELLS);
    let mut texts = vec![Value::Object(state.clone()).to_string()];
    texts.extend(options.fragments.iter().cloned());
    let alphabet = character_alphabet(&texts);
    let values: HashMap<&str, &str> = alphabet
        .iter()
        .map(|symbol| (symbol.key.as_str(), symbol.value.as_str()))
        .collect();
    let character_criteria: Criteria = alphabet
        .iter()
        .map(|symbol| {
            let description = if symbol.key == "END" {
                "The text has ended. This position is at or after its end.".to_owned()
            } else {
                describe_character(&symbol.value)
            };
            (symbol.key.clone(), description)
        })
        .collect();
    let base_context = compact_context(state);
    let sizes: IndexSet<usize> = once(max_cells)
        .chain(CAPACITIES.into_iter().filter(|size| *size <= max_cells))
        .collect();
    let mut capacity = if sizes.len() == 1 {
        max_cells
    } else {
        let criteria: Criteria = sizes
            .iter()
            .map(|size| {
                (
                    format!("cells_{size}"),
                    format!("Allocate {size} character positions including END/padding."),
                )
            })
            .collect();
        let shape = with_generation(
            &base_context,
            json!({ "field": field, "description": description, "phase": "shape", "maxCells": max_cells }),
        );
        let selected = decisions
            .choose(
                &shape,
                &format!("Allocate an output grid for {field}. {description} Select the smallest offered capacity that holds the COMPLETE text plus at least one END cell. All its cells will be scored in parallel, not appended sequentially."),
                &criteria,
            )
            .await?;
        selected
            .strip_prefix("cells_")
            .and_then(|size| size.parse().ok())
            .unwrap_or(max_cells)
    };
    let columns = capacity.min(32);
    let too_large = || {
        Error::limit(format!(
            "Grid context for {field} exceeds the safe request size; reduce task/context size."
        ))
    };
    let mut previous = String::new();
    let mut feedback = String::new();
    let mut repairs = 0;
    let mut round = 0;
    loop {
        decisions.throw_if_aborted()?;
        round += 1;
        let shape = Round {
            field,
            rows: capacity.div_ceil(columns),
            columns,
            round,
            capacity,
        };
        options.emit(shape.update(0, 0, Vec::new())).await?;
        let grid = json!({ "rows": shape.rows, "columns": columns, "capacity": capacity, "alphabet": alphabet });
        let context = with_generation(
            &base_context,
            json!({ "field": field, "description": description, "decoder": "grid", "phase": "cells", "round": round, "grid": grid, "previous": utf16_prefix(&previous, 8192), "feedback": feedback }),
        );
        let repair = if feedback.is_empty() {
            String::new()
        } else {
            format!("Repair the previous draft in generation.previous: {feedback}.\n")
        };
        let instructions = format!(
            "Construct the COMPLETE raw {field}. {description}\nTask: {}. Current action: {}.\nThe output is a row-major character grid with {columns} columns and {capacity} cells. Grid row boundaries do NOT insert newlines; choose a newline character where needed.\nChoose the SINGLE CHARACTER belonging at this position of the entire coherent minimal output. Think of the complete text before choosing this position. Choose END at every position at or after the end of the output. Keep literal spaces/newlines exact. For new source prefer conventional minimal formatting, double-quoted strings and a final newline. No presentation fences unless requested.\n{repair}",
            state
                .get("task")
                .map_or_else(|| "{}".to_owned(), Value::to_string),
            state.get("action").map(text_of).unwrap_or_default(),
        );
        let question_text = &|index: usize| {
            format!(
                "{instructions}Which character is at absolute index {index} (zero based), output cell [{}, {}]?",
                index / columns,
                index % columns
            )
        };
        let question = |index: usize| choice_question(&question_text(index), &character_criteria);
        let request_bytes = |batch: &[(String, usize)]| {
            let questions: Map<String, Value> = batch
                .iter()
                .map(|(key, index)| (key.clone(), question(*index)))
                .collect();
            json_bytes(&json!({ "state": context, "questions": questions }))
        };
        let framing = json_bytes(&json!({ "state": context, "questions": {} }));
        let mut batches: Vec<Vec<(String, usize)>> = Vec::new();
        let mut batch: Vec<(String, usize)> = Vec::new();
        let mut batch_bytes = framing;
        for index in 0..capacity {
            let key = format!("cell_{}_{}", index / columns, index % columns);
            let entry_bytes = json_bytes(&single(&key, question(index))) - 2;
            if !batch.is_empty()
                && (batch.len() >= batch_size
                    || batch_bytes + entry_bytes + 1 > MAX_GRID_REQUEST_BYTES)
            {
                if request_bytes(&batch) > MAX_GRID_REQUEST_BYTES {
                    return Err(too_large());
                }
                batches.push(std::mem::take(&mut batch));
                batch_bytes = framing;
            }
            batch_bytes += entry_bytes + usize::from(!batch.is_empty());
            batch.push((key, index));
            if batch_bytes > MAX_GRID_REQUEST_BYTES {
                return Err(too_large());
            }
        }
        if !batch.is_empty() {
            if request_bytes(&batch) > MAX_GRID_REQUEST_BYTES {
                return Err(too_large());
            }
            batches.push(batch);
        }
        decisions.assert_request_budget(count(batches.len()))?;
        let controller = &AbortController::new();
        let scoped = &decisions.fork(&controller.signal());
        let values = &values;
        let character_criteria = &character_criteria;
        let context = &context;
        let shape = &shape;
        let shared = &Mutex::new(GridState {
            cells: vec![None; capacity],
            completed: 0,
            bytes: 0,
        });
        for chunk in batches.chunks(concurrency) {
            let outcomes = join_all(chunk.iter().map(|batch| async move {
                let result = async {
                    let questions: IndexMap<String, String> = batch
                        .iter()
                        .map(|(key, index)| (key.clone(), question_text(*index)))
                        .collect();
                    let choices = scoped
                        .choose_many(context, questions, character_criteria)
                        .await?;
                    let (patches, completed, bytes) = {
                        let mut grid = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        let mut patches = Vec::with_capacity(batch.len());
                        for (key, index) in batch {
                            let selected = choices.get(key).ok_or_else(|| {
                                Error::invalid(format!("Missing grid answer for {key}."))
                            })?;
                            let value = values
                                .get(selected.choice.as_str())
                                .map(|value| (*value).to_owned())
                                .ok_or_else(|| {
                                    Error::invalid(format!(
                                        "Unknown grid symbol {}.",
                                        selected.choice
                                    ))
                                })?;
                            grid.bytes += value.len();
                            grid.cells[*index] = Some(value.clone());
                            patches.push(ScoredCell {
                                index: count(*index),
                                row: count(index / columns),
                                column: count(index % columns),
                                score: selected.score,
                                value,
                                probabilities: selected.probabilities.clone(),
                            });
                        }
                        grid.completed += batch.len();
                        (patches, grid.completed, grid.bytes)
                    };
                    options.emit(shape.update(completed, bytes, patches)).await
                }
                .await;
                if let Err(error) = &result {
                    controller.abort(error.message().to_owned());
                }
                result
            }))
            .await;
            if let Some(error) = outcomes.into_iter().find_map(Result::err) {
                return Err(error);
            }
        }
        let (cells, completed, written) = {
            let mut grid = shared.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut grid.cells), grid.completed, grid.bytes)
        };
        let cells: Vec<String> = cells.into_iter().map(Option::unwrap_or_default).collect();
        previous = cells.concat();
        let Some(end) = cells.iter().position(String::is_empty) else {
            repairs += 1;
            if repairs >= 3 {
                return Err(Error::limit(format!(
                    "Grid for {field} produced no END after {repairs} rounds; incomplete text was not executed."
                )));
            }
            if capacity >= max_cells {
                return Err(Error::limit(format!(
                    "Scored grid exhausted {max_cells} cells for {field} without END; incomplete text was not executed."
                )));
            }
            capacity = max_cells.min(capacity * 2);
            "The previous grid contained no END cell. Use this larger grid for the entire output, followed by END/padding.".clone_into(&mut feedback);
            continue;
        };
        let text = cells[..end].concat();
        let syntax = syntax_feedback(state, field, &text);
        if cells[end..].iter().any(|cell| !cell.is_empty()) {
            "There are characters after END. Produce contiguous text, then only END/padding.".clone_into(&mut feedback);
        } else if text.is_empty() && !options.allow_empty {
            "This field requires nonempty text.".clone_into(&mut feedback);
        } else if text.len() > options.max_bytes {
            return Err(Error::limit(format!("{field} exceeds its byte limit; text was not executed.")));
        } else if !syntax.is_empty()
            && decisions
                .probability(
                    &with_generation(&base_context, json!({ "field": field, "phase": "validate", "draft": text, "syntax": syntax })),
                    "Does the user explicitly request intentionally invalid or incomplete JavaScript/TypeScript source? Answer no for ordinary source creation.",
                    None,
                )
                .await?
                < 0.85
        {
            feedback = format!("Compiler syntax errors: {}.", json!(syntax));
        } else if decisions
            .probability(
                &with_generation(&base_context, json!({ "field": field, "description": description, "phase": "validate", "draft": text })),
                &format!("Does this COMPLETE decoded {field} satisfy its exact requirements? {description} Draft: {}. Answer no for missing text, mangled characters, guessed/invented results, or an unrequested empty field. This checks the argument, not completion of the whole task.", Value::String(text.clone())),
                None,
            )
            .await?
            < 0.85
        {
            "The decoded text failed its task-specific correctness check. Repair the whole grid in parallel.".clone_into(&mut feedback);
        } else {
            let mut progress = shape.text_progress(completed, written);
            progress.bytes = Some(count(text.len()));
            progress.cursor = grid_cursor(&text);
            options
                .emit(TextUpdate {
                    field: field.to_owned(),
                    value: text.clone(),
                    done: true,
                    change: Some(TextChange::Replace { replace: text.clone() }),
                    progress: Some(progress),
                })
                .await?;
            return Ok(text);
        }
        repairs += 1;
        if repairs >= 3 {
            return Err(Error::limit(format!(
                "Scored grid for {field} failed validation after {repairs} rounds; text was not executed. {feedback}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use jev_sdk::Signal;
    use jev_sdk::testing::{ScriptedProvider, response};
    use serde_json::Map;

    use super::*;
    use crate::run_context::RunContext;

    fn one_hot(question: &Value, choice: &str) -> Value {
        let probabilities: Map<String, Value> = question["criteria"]
            .as_object()
            .map(|criteria| {
                criteria
                    .keys()
                    .map(|key| (key.clone(), json!(f64::from(u8::from(key == choice)))))
                    .collect()
            })
            .unwrap_or_default();
        json!({ "type": "choice", "choice": choice, "confidence": 1, "probabilities": probabilities })
    }

    fn painter(
        paint: impl Fn(u64, usize) -> Option<String> + Send + Sync + 'static,
    ) -> Arc<ScriptedProvider> {
        ScriptedProvider::responder(Box::new(move |state, questions| {
            let generation = &state["generation"];
            let mut answers = Map::new();
            for (key, question) in questions.as_object().into_iter().flatten() {
                let answer = if question["type"] == "noul" {
                    let invalid = question["instructions"]
                        .as_str()
                        .is_some_and(|text| text.contains("intentionally invalid"));
                    json!({ "type": "noul", "noul": u8::from(!invalid) })
                } else if let Some(cell) = key.strip_prefix("cell_") {
                    let mut parts = cell
                        .split('_')
                        .filter_map(|part| part.parse::<usize>().ok());
                    let (row, column) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
                    let columns = generation["grid"]["columns"]
                        .as_u64()
                        .and_then(|columns| usize::try_from(columns).ok())
                        .unwrap_or(1);
                    let value = paint(
                        generation["round"].as_u64().unwrap_or(0),
                        row * columns + column,
                    )
                    .unwrap_or_default();
                    let symbol = generation["grid"]["alphabet"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|symbol| symbol["value"] == json!(value))
                        .and_then(|symbol| symbol["key"].as_str())
                        .unwrap_or("END")
                        .to_owned();
                    one_hot(question, &symbol)
                } else {
                    let keys: Vec<String> = question["criteria"]
                        .as_object()
                        .map(|criteria| criteria.keys().cloned().collect())
                        .unwrap_or_default();
                    let first = keys
                        .iter()
                        .find(|key| *key == "cells_8")
                        .or_else(|| keys.first())
                        .cloned()
                        .unwrap_or_default();
                    one_hot(question, &first)
                };
                answers.insert(key.clone(), answer);
            }
            Ok(response(Value::Object(answers)))
        }))
    }

    fn decisions(provider: Arc<ScriptedProvider>) -> Decisions {
        Decisions::new(provider, 100, &Signal::never(), 4, RunContext::new(), None)
    }

    fn options(max_steps: usize) -> GenerateOptions {
        GenerateOptions {
            max_steps,
            max_bytes: 100,
            grid_batch_size: Some(2),
            concurrency: Some(4),
            ..GenerateOptions::default()
        }
    }

    fn target(text: &'static str) -> impl Fn(u64, usize) -> Option<String> + Send + Sync {
        move |_, index| text.chars().nth(index).map(String::from)
    }

    async fn grid(provider: Arc<ScriptedProvider>, max_steps: usize) -> Result<String> {
        generate_scored_grid(
            &decisions(provider),
            &State::new(),
            "content",
            "Exact text.",
            &options(max_steps),
            &|_, _, _| Vec::new(),
        )
        .await
    }

    #[tokio::test]
    async fn every_cell_is_one_choice_and_the_text_decodes_up_to_end() {
        let provider = painter(target("ab\ncd"));
        let updates = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&updates);
        let mut options = options(8);
        options.on_text = Some(Arc::new(move |update| {
            assert!(!matches!(update.change, Some(TextChange::Grid { .. })) || !update.done);
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }));
        let text = generate_scored_grid(
            &decisions(Arc::clone(&provider)),
            &State::new(),
            "content",
            "Write a file.",
            &options,
            &|_, _, _| Vec::new(),
        )
        .await;
        assert_eq!(text.ok().as_deref(), Some("ab\ncd"));
        let cells: usize = provider
            .requests()
            .iter()
            .map(|(_, questions)| {
                questions.as_object().map_or(0, |questions| {
                    questions
                        .keys()
                        .filter(|key| key.starts_with("cell_"))
                        .count()
                })
            })
            .sum();
        assert_eq!(cells, 8);
        assert!(updates.load(Ordering::SeqCst) >= 5);
    }

    #[tokio::test]
    async fn a_grid_without_end_stops_after_three_rounds() {
        let rounds = Arc::new(Mutex::new(IndexSet::new()));
        let seen = Arc::clone(&rounds);
        let provider = painter(move |round, _| {
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(round);
            Some("x".to_owned())
        });
        let error = grid(provider, 64)
            .await
            .err()
            .map(|error| error.message().to_owned())
            .unwrap_or_default();
        assert!(error.contains("no END after 3 rounds"), "{error}");
        assert_eq!(
            rounds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[tokio::test]
    async fn characters_after_end_repair_the_whole_grid() {
        let provider = painter(|round, index| match (round, index) {
            (1, 1) => None,
            (_, index) => "abc".chars().nth(index).map(String::from),
        });
        assert_eq!(
            grid(Arc::clone(&provider), 8).await.ok().as_deref(),
            Some("abc")
        );
        let rounds: IndexSet<u64> = provider
            .requests()
            .iter()
            .filter_map(|(state, _)| state["generation"]["round"].as_u64())
            .collect();
        assert_eq!(rounds.into_iter().collect::<Vec<_>>(), [1, 2]);
    }

    #[tokio::test]
    async fn compiler_errors_trigger_a_repair_round() {
        let provider = painter(|round, index| {
            if round == 1 {
                "x(".chars().nth(index)
            } else {
                "x()".chars().nth(index)
            }
            .map(String::from)
        });
        let mut state = State::new();
        state.insert("argumentsSoFar".to_owned(), json!({ "path": "main.js" }));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let text = generate_scored_grid(
            &decisions(Arc::clone(&provider)),
            &state,
            "content",
            "Code.",
            &options(8),
            &move |state, field, text| {
                seen.fetch_add(1, Ordering::SeqCst);
                crate::generation::syntax_feedback(state, field, text)
            },
        )
        .await;
        assert_eq!(text.ok().as_deref(), Some("x()"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn alphabet_keys_special_characters_and_adds_unicode_from_the_task() {
        let alphabet = character_alphabet(&["héllo \u{1f30d}".to_owned()]);
        let keys: Vec<&str> = alphabet.iter().map(|symbol| symbol.key.as_str()).collect();
        assert_eq!(
            keys.iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            alphabet.len()
        );
        assert!(
            alphabet
                .iter()
                .all(|symbol| symbol.value.chars().count() == usize::from(symbol.key != "END"))
        );
        assert!(keys.contains(&"DOUBLE_QUOTE") && keys.contains(&"NEWLINE") && keys.contains(&"é"));
        assert_eq!(keys.last(), Some(&"END"));
        for value in ["\u{1f30d}", "\u{e9}", " ", "\n", "\t", "\r", ""] {
            assert!(alphabet.iter().any(|symbol| symbol.value == value));
        }
        assert_eq!(describe_character("\n"), "one newline");
        assert_eq!(describe_character("a"), "the character a");
        assert_eq!(
            grid_cursor("ab\ncd"),
            GridCursor {
                row: 1,
                column: 2,
                offset: 5
            }
        );
    }
}
