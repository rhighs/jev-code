use std::collections::HashSet;
use std::fmt::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use jev_sdk::DecisionProvider;
use jev_sdk::Signal;
use serde_json::{Value, json};

use crate::decision_context::{self, ContextPart};
use crate::decisions::{Decisions, State};
use crate::grid::MAX_GRID_REQUEST_BYTES;
use crate::run_context::RunContext;
use crate::timing;
use crate::types::{DecisionEventData, Error, EventBody, HarnessEvent, Result, uuid_v4};

const FAIL: usize = 125;
const MAX_CHOICES: usize = 100;
const DEFAULT_CONCURRENCY: usize = 4;
const LEVELS: [&str; 4] = [
    "does not satisfy",
    "partially satisfies",
    "mostly satisfies",
    "fully satisfies",
];

pub const DECIDE_HELP: &str = "jev-code decide [options] [\"<question>\"]\n\nModes (choose one):\n  \"<question>\" --choices a,b  Choose one label for stdin; prints \"label confidence\" and exits with the label index\n  --true \"<statement>\"        Print the probability the statement holds for stdin; exits 0 at or above --threshold (0.5)\n  --score \"<criterion>\"       Print the expected level over a four-level rubric for stdin\n  --spec <file.json>          Run [{ question, choices } | { true, threshold? } | { score }] over stdin\n\nOptions:\n  --threshold <0..1>          Cutoff for --true (default 0.5)\n  --lines                     Evaluate each non-empty line independently with --true or --score\n  --json                      Emit each answer as a decision event JSON line\n  --truncate                  Decide on the UTF-8 head when stdin exceeds the request budget\n  -h, --help                  Show this help\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecideResult {
    pub stdout: String,
    pub stderr: String,
    pub code: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SpecEntry {
    Choices {
        question: String,
        choices: Vec<String>,
    },
    True {
        statement: String,
        threshold: Option<f64>,
    },
    Score {
        criteria: String,
    },
}

#[derive(Default)]
struct Arguments {
    values: State,
    positionals: Vec<String>,
}

impl Arguments {
    fn parse(argv: &[String]) -> Result<Self> {
        let mut args = Self::default();
        let mut words = argv.iter();
        while let Some(word) = words.next() {
            if word == "--" {
                args.positionals.extend(words.cloned());
                break;
            }
            if !word.starts_with('-') || word == "-" {
                args.positionals.push(word.clone());
                continue;
            }
            let flag = word.strip_prefix("--").unwrap_or(word);
            let (name, inline) = flag
                .split_once('=')
                .map_or((flag, None), |(name, value)| (name, Some(value)));
            let value = match name {
                "choices" | "true" | "score" | "spec" | "threshold" => {
                    let value = inline
                        .map(str::to_owned)
                        .or_else(|| words.next().cloned())
                        .ok_or_else(|| Error::failed(format!("--{name} needs a value.")))?;
                    if inline.is_none() && value.starts_with("--") {
                        return Err(Error::failed(format!("--{name} needs a value.")));
                    }
                    Value::String(value)
                }
                "lines" | "json" | "truncate" | "help" if inline.is_none() => Value::Bool(true),
                _ if word == "-h" => Value::Bool(true),
                _ => return Err(Error::failed(format!("Unknown or invalid option {word}."))),
            };
            let key = if word == "-h" { "help" } else { name };
            args.values.insert(key.to_owned(), value);
        }
        Ok(args)
    }

    fn text(&self, key: &str) -> &str {
        self.values
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn has(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }
}

fn labels(raw: &[String]) -> Result<Vec<String>> {
    let labels: Vec<String> = raw.iter().map(|label| label.trim().to_owned()).collect();
    if labels.iter().any(String::is_empty) {
        return Err(Error::failed("--choices labels must be non-empty."));
    }
    if labels.iter().collect::<HashSet<_>>().len() != labels.len() {
        return Err(Error::failed("--choices labels must be unique."));
    }
    if !(2..=MAX_CHOICES).contains(&labels.len()) {
        return Err(Error::failed(format!(
            "--choices needs 2 to {MAX_CHOICES} labels."
        )));
    }
    Ok(labels)
}

fn threshold(raw: &Value, flag: &str) -> Result<f64> {
    let value = match raw {
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Number(number) => number.as_f64(),
        _ => None,
    };
    value
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
        .ok_or_else(|| Error::failed(format!("{flag} must be a number between 0 and 1.")))
}

pub fn parse_spec(text: &str) -> Result<Vec<SpecEntry>> {
    let parsed: Value =
        serde_json::from_str(text).map_err(|error| Error::failed(error.to_string()))?;
    let entries = parsed
        .as_array()
        .filter(|entries| !entries.is_empty())
        .ok_or_else(|| Error::failed("--spec must be a non-empty JSON array."))?;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let object = entry
                .as_object()
                .ok_or_else(|| Error::failed(format!("--spec entry {index} must be an object.")))?;
            let modes: Vec<&str> = ["choices", "true", "score"]
                .into_iter()
                .filter(|key| object.contains_key(*key))
                .collect();
            if modes.len() != 1 {
                return Err(Error::failed(format!(
                    "--spec entry {index} needs exactly one of choices, true, score."
                )));
            }
            let cutoff = object
                .get("threshold")
                .map(|raw| threshold(raw, &format!("--spec entry {index} threshold")))
                .transpose()?;
            match modes[0] {
                "choices" => {
                    let question = entry["question"].as_str().filter(|text| !text.is_empty());
                    let choices: Option<Vec<String>> =
                        entry["choices"].as_array().and_then(|values| {
                            values
                                .iter()
                                .map(|value| value.as_str().map(str::to_owned))
                                .collect()
                        });
                    let (Some(question), Some(choices)) = (question, choices) else {
                        return Err(Error::failed(format!(
                            "--spec entry {index} needs a question and a string array of choices."
                        )));
                    };
                    Ok(SpecEntry::Choices {
                        question: question.to_owned(),
                        choices: labels(&choices)?,
                    })
                }
                "true" => entry["true"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(|statement| SpecEntry::True {
                        statement: statement.to_owned(),
                        threshold: cutoff,
                    })
                    .ok_or_else(|| {
                        Error::failed(format!("--spec entry {index}: true must be a statement."))
                    }),
                _ => entry["score"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(|criteria| SpecEntry::Score {
                        criteria: criteria.to_owned(),
                    })
                    .ok_or_else(|| {
                        Error::failed(format!(
                            "--spec entry {index}: score must be a criteria string."
                        ))
                    }),
            }
        })
        .collect()
}

fn shrink_text(value: &Value, level: usize) -> Option<Value> {
    let text = value.as_str()?;
    let keep = MAX_GRID_REQUEST_BYTES.checked_sub(level.checked_mul(1024)?)?;
    if keep == 0 {
        return None;
    }
    let mut end = keep.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(Value::String(text[..end].to_owned()))
}

struct Answer {
    data: DecisionEventData,
    value: Value,
    line: Value,
}

async fn ask(root: &Decisions, input: &str, entry: &SpecEntry) -> Result<Answer> {
    let captured = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&captured);
    let decisions = root.observe(Arc::new(move |mut data| {
        data.identity.field = Some("stdin".to_owned());
        *sink.lock().unwrap_or_else(PoisonError::into_inner) = Some(data);
        Box::pin(async { Ok(()) })
    }));
    let state: State = [("input".to_owned(), json!(input))].into_iter().collect();
    let (value, mut line) = match entry {
        SpecEntry::Choices { question, choices } => {
            let criteria = choices
                .iter()
                .map(|label| (label.clone(), label.clone()))
                .collect();
            let choice = decisions.choose(&state, question, &criteria).await?;
            (
                json!(choice),
                json!({ "question": question, "choice": choice }),
            )
        }
        SpecEntry::True {
            statement,
            threshold,
        } => {
            let value = decisions
                .probability(
                    &state,
                    &format!("Is the following statement true of the input? {statement}"),
                    None,
                )
                .await?;
            let mut line =
                json!({ "question": statement, "probability": crate::types::num(value) });
            if let Some(threshold) = threshold {
                line["choice"] = json!((value >= *threshold).to_string());
            }
            (json!(value), line)
        }
        SpecEntry::Score { criteria } => {
            let levels: Vec<String> = LEVELS
                .iter()
                .map(|level| format!("{level} \"{criteria}\""))
                .collect();
            let result = decisions
                .score(
                    &state,
                    &format!("Rate how well the input satisfies the criteria: {criteria}"),
                    &levels,
                    None,
                )
                .await?;
            (
                json!(result.expected),
                json!({ "question": criteria, "score": crate::types::num(result.expected) }),
            )
        }
    };
    let data = captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(|| Error::failed("Jev returned no decision."))?;
    if matches!(entry, SpecEntry::Choices { .. }) {
        line["confidence"] = json!(data.confidence);
    }
    if !matches!(entry, SpecEntry::True { .. }) {
        line["options"] = json!(data.options);
    }
    Ok(Answer { data, value, line })
}

fn event(data: DecisionEventData, run_id: &str, started: Instant) -> Result<String> {
    let event = HarnessEvent {
        body: EventBody::Decision(data),
        run_id: run_id.to_owned(),
        timestamp: timing::utc_now_rfc3339(),
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        turn: 0,
    };
    serde_json::to_string(&event)
        .map(|text| format!("{text}\n"))
        .map_err(|error| Error::failed(error.to_string()))
}

#[derive(Clone, Debug, PartialEq)]
pub enum DecideMode {
    Help,
    Choices {
        question: String,
        choices: Vec<String>,
    },
    True {
        statement: String,
        cutoff: f64,
        has_threshold: bool,
    },
    Score {
        criteria: String,
    },
    Spec {
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedDecide {
    pub mode: DecideMode,
    pub lines: bool,
    pub json: bool,
    pub truncate: bool,
}

pub fn parse_decide_args(argv: &[String]) -> Result<ParsedDecide> {
    let args = Arguments::parse(argv)?;
    if args.has("help") {
        return Ok(ParsedDecide {
            mode: DecideMode::Help,
            lines: false,
            json: false,
            truncate: false,
        });
    }
    let modes: Vec<&str> = ["choices", "true", "score", "spec"]
        .into_iter()
        .filter(|key| args.has(key))
        .collect();
    if modes.len() != 1 {
        return Err(Error::failed(
            "Use exactly one of \"<question>\" --choices a,b, --true \"<statement>\", --score \"<criterion>\", or --spec <file.json>.",
        ));
    }
    let mode = modes[0];
    if mode == "choices" {
        if args.positionals.len() != 1 || args.positionals[0].is_empty() {
            return Err(Error::failed("--choices needs one question."));
        }
    } else if !args.positionals.is_empty() {
        return Err(Error::failed(format!(
            "--{mode} takes no positional question."
        )));
    }
    if args.has("lines") && !matches!(mode, "true" | "score") {
        return Err(Error::failed("--lines works with --true or --score."));
    }
    if args.has("threshold") && mode != "true" {
        return Err(Error::failed("--threshold works with --true."));
    }
    let cutoff = args
        .values
        .get("threshold")
        .map(|raw| threshold(raw, "--threshold"))
        .transpose()?
        .unwrap_or(0.5);
    if matches!(mode, "true" | "score") && args.text(mode).is_empty() {
        return Err(Error::failed(format!(
            "--{mode} needs {}.",
            if mode == "true" {
                "a statement"
            } else {
                "a criterion"
            }
        )));
    }
    let parsed_mode = match mode {
        "choices" => DecideMode::Choices {
            question: args.positionals[0].clone(),
            choices: labels(
                &args
                    .text("choices")
                    .split(',')
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            )?,
        },
        "true" => DecideMode::True {
            statement: args.text("true").to_owned(),
            cutoff,
            has_threshold: args.has("threshold"),
        },
        "score" => DecideMode::Score {
            criteria: args.text("score").to_owned(),
        },
        _ => DecideMode::Spec {
            path: args.text("spec").to_owned(),
        },
    };
    Ok(ParsedDecide {
        mode: parsed_mode,
        lines: args.has("lines"),
        json: args.has("json"),
        truncate: args.has("truncate"),
    })
}

async fn execute(
    argv: &[String],
    input: &str,
    provider: Arc<dyn DecisionProvider>,
    stderr: &mut String,
) -> Result<(String, usize)> {
    let started = Instant::now();
    let id = uuid_v4()?;
    let parsed = parse_decide_args(argv)?;
    if matches!(parsed.mode, DecideMode::Help) {
        return Ok((DECIDE_HELP.to_owned(), 0));
    }
    let spec = match &parsed.mode {
        DecideMode::Spec { path } => {
            let text = tokio::fs::read_to_string(path)
                .await
                .map_err(|error| Error::failed(error.to_string()))?;
            parse_spec(&text)?
        }
        _ => Vec::new(),
    };
    let question = match &parsed.mode {
        DecideMode::Choices { question, .. } => question.as_str(),
        DecideMode::True { statement, .. } => statement.as_str(),
        DecideMode::Score { criteria } => criteria.as_str(),
        DecideMode::Spec { .. } | DecideMode::Help => "",
    };
    let (context, trimmed) = decision_context::build_decision_context(
        &[ContextPart {
            key: "input".to_owned(),
            value: json!(input),
            required: false,
            shrink: Some(shrink_text),
        }],
        &|parts| crate::decisions::json_bytes(&json!({ "state": parts, "question": question })),
        MAX_GRID_REQUEST_BYTES,
    );
    let text = context
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !trimmed.is_empty() {
        if !parsed.truncate {
            return Err(Error::failed(format!(
                "input is {} bytes; only {} fit. Pass --truncate to decide on the head alone.",
                input.len(),
                text.len()
            )));
        }
        let _ = writeln!(stderr, "input truncated to {} bytes", text.len());
    }
    let lines: Vec<&str> = if parsed.lines {
        text.split('\n')
            .filter(|line| !line.trim().is_empty())
            .collect()
    } else {
        Vec::new()
    };
    let count = if parsed.lines {
        lines.len()
    } else if matches!(parsed.mode, DecideMode::Spec { .. }) {
        spec.len()
    } else {
        1
    };
    let concurrency = count.clamp(1, DEFAULT_CONCURRENCY);
    let root = Decisions::new(
        provider,
        u64::try_from(count).unwrap_or(u64::MAX - 2) + 2,
        &Signal::never(),
        concurrency,
        RunContext::new(),
        None,
    );
    let (cutoff, has_threshold, is_true, entry) = match &parsed.mode {
        DecideMode::Choices { question, choices } => (
            0.5,
            false,
            false,
            Some(SpecEntry::Choices {
                question: question.clone(),
                choices: choices.clone(),
            }),
        ),
        DecideMode::True {
            statement,
            cutoff,
            has_threshold,
        } => (
            *cutoff,
            *has_threshold,
            true,
            Some(SpecEntry::True {
                statement: statement.clone(),
                threshold: None,
            }),
        ),
        DecideMode::Score { criteria } => (
            0.5,
            false,
            false,
            Some(SpecEntry::Score {
                criteria: criteria.clone(),
            }),
        ),
        DecideMode::Spec { .. } | DecideMode::Help => (0.5, false, false, None),
    };
    let mut out = String::new();
    let mut code = 0;
    if parsed.lines {
        let entry = entry
            .as_ref()
            .ok_or_else(|| Error::failed("Missing line mode."))?;
        let root_ref = &root;
        let mut ranked: Vec<(usize, &str, Answer)> = stream::iter(
            lines
                .iter()
                .copied()
                .enumerate()
                .map(|(index, line)| async move {
                    Ok::<_, Error>((index, line, ask(root_ref, line, entry).await?))
                }),
        )
        .buffer_unordered(concurrency)
        .try_collect()
        .await?;
        ranked.sort_by(|a, b| {
            b.2.value
                .as_f64()
                .unwrap_or_default()
                .total_cmp(&a.2.value.as_f64().unwrap_or_default())
                .then_with(|| a.0.cmp(&b.0))
        });
        for (_, line, mut answer) in ranked {
            let value = answer.value.as_f64().unwrap_or_default();
            if is_true && has_threshold && value < cutoff {
                continue;
            }
            answer.data.line = Some(line.to_owned());
            if parsed.json {
                out.push_str(&event(answer.data, &id, started)?);
            } else {
                let _ = writeln!(out, "{value:.2}\t{line}");
            }
        }
    } else if matches!(parsed.mode, DecideMode::Spec { .. }) {
        let root_ref = &root;
        let answers: Vec<Answer> =
            stream::iter(spec.iter().map(|entry| ask(root_ref, text, entry)))
                .buffered(concurrency)
                .try_collect()
                .await?;
        for answer in answers {
            if parsed.json {
                out.push_str(&event(answer.data, &id, started)?);
            } else {
                let _ = writeln!(out, "{}", answer.line);
            }
        }
    } else if let Some(entry) = entry {
        let answer = ask(&root, text, &entry).await?;
        let plain = match entry {
            SpecEntry::Choices { choices, .. } => {
                let label = answer.value.as_str().unwrap_or_default();
                code = choices
                    .iter()
                    .position(|choice| choice == label)
                    .ok_or_else(|| Error::failed("Jev returned an unavailable choice."))?;
                format!(
                    "{label} {:.2}\n",
                    answer.data.confidence.unwrap_or_default()
                )
            }
            SpecEntry::True { .. } => {
                let value = answer.value.as_f64().unwrap_or_default();
                code = usize::from(value < cutoff);
                format!("{value:.2}\n")
            }
            SpecEntry::Score { .. } => {
                let value = answer.value.as_f64().unwrap_or_default();
                let level = (0..LEVELS.len())
                    .find(|index| {
                        value.round() == f64::from(u32::try_from(*index).unwrap_or_default())
                    })
                    .unwrap_or_default();
                format!("{value:.2} {}\n", LEVELS[level])
            }
        };
        if parsed.json {
            out.push_str(&event(answer.data, &id, started)?);
        } else {
            out.push_str(&plain);
        }
    }
    Ok((out, code))
}

pub async fn run_decide(
    argv: &[String],
    input: &str,
    provider: Arc<dyn DecisionProvider>,
) -> DecideResult {
    let mut stderr = String::new();
    match execute(argv, input, provider, &mut stderr).await {
        Ok((stdout, code)) => DecideResult {
            stdout,
            stderr,
            code,
        },
        Err(error) => {
            let _ = writeln!(stderr, "decide: {error}");
            DecideResult {
                stdout: String::new(),
                stderr,
                code: FAIL,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use jev_sdk::ApiError;
    use jev_sdk::testing::{self, ScriptedProvider};

    use super::*;

    fn fake(choice: &'static str, confidence: f64) -> Arc<ScriptedProvider> {
        ScriptedProvider::responder(Box::new(move |state, questions| {
            let answers: State = questions.as_object().into_iter().flatten().map(|(key, question)| {
                let answer = match question["type"].as_str().unwrap_or_default() {
                    "choice" => {
                        let criteria = question["criteria"].as_object().cloned().unwrap_or_default();
                        let divisor = f64::from(u32::try_from(criteria.len().saturating_sub(1)).unwrap_or(1));
                        let probabilities: State = criteria.keys().map(|label| (label.clone(), json!(if label == choice { confidence } else { ((1.0 - confidence) / divisor * 10000.0).round() / 10000.0 }))).collect();
                        json!({ "type": "choice", "choice": choice, "confidence": confidence, "probabilities": probabilities })
                    }
                    "noul" => testing::noul_answer(match state["input"].as_str().unwrap_or_default() { "low" => 0.1, "mid" => 0.5, "high" => 0.9, _ => 0.91 }),
                    _ => {
                        let levels: Vec<&str> = question["criteria"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                        let probabilities = match state["input"].as_str().unwrap_or_default() {
                            "a" => [1.0, 0.0, 0.0, 0.0], "bb" => [0.0, 1.0, 0.0, 0.0], "ccc" => [0.0, 0.0, 0.0, 1.0], _ => [0.0, 0.0, 0.5, 0.5],
                        };
                        testing::score_answer(&levels, &probabilities)
                    }
                };
                (key.clone(), answer)
            }).collect();
            Ok(
                json!({ "model": "fake", "usage": { "input_tokens": 1, "output_tokens": 0 }, "answers": answers }),
            )
        }))
    }

    async fn run(args: &[&str], input: &str, provider: Arc<dyn DecisionProvider>) -> DecideResult {
        run_decide(
            &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            input,
            provider,
        )
        .await
    }

    fn parsed(text: &str) -> Value {
        match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => panic!("invalid JSON: {error}"),
        }
    }

    #[tokio::test]
    async fn choice_prints_confidence_exits_with_index_and_sends_labels_and_stdin() {
        let provider = fake("b", 0.93);
        let result = run(
            &["pick", "--choices", "a, b ,c"],
            "text",
            Arc::<ScriptedProvider>::clone(&provider),
        )
        .await;
        assert_eq!(
            result,
            DecideResult {
                stdout: "b 0.93\n".to_owned(),
                stderr: String::new(),
                code: 1
            }
        );
        let requests = provider.requests();
        assert_eq!(requests[0].0["input"], "text");
        assert_eq!(
            requests[0]
                .1
                .as_object()
                .and_then(|questions| questions.values().next())
                .map(|question| &question["criteria"]),
            Some(&json!({ "a": "a", "b": "b", "c": "c" }))
        );
        assert_eq!(
            run(&["q", "--choices", "yes,no"], "text", fake("no", 0.6))
                .await
                .stdout,
            "no 0.60\n"
        );
    }

    #[tokio::test]
    async fn truth_prints_probability_and_exits_by_threshold() {
        let pass = run(&["--true", "error"], "text", fake("yes", 0.93)).await;
        assert_eq!(pass.stdout, "0.91\n");
        assert_eq!(pass.code, 0);
        let fail = run(
            &["--true", "error", "--threshold", "0.95"],
            "text",
            fake("yes", 0.93),
        )
        .await;
        assert_eq!(fail.stdout, "0.91\n");
        assert_eq!(fail.code, 1);
        assert_eq!(
            run(&["--true", "error"], "low", fake("yes", 0.93))
                .await
                .code,
            1
        );
    }

    #[tokio::test]
    async fn score_prints_expected_level_and_label() {
        let result = run(&["--score", "relevance"], "text", fake("yes", 0.93)).await;
        assert_eq!(result.stdout, "2.50 fully satisfies\n");
        assert_eq!(result.code, 0);
        assert_eq!(
            run(&["--score", "relevance"], "bb", fake("yes", 0.93))
                .await
                .stdout,
            "1.00 partially satisfies\n"
        );
    }

    #[tokio::test]
    async fn lines_rank_by_score_or_probability_and_filter_only_explicit_truth_thresholds() {
        let provider = fake("yes", 0.93);
        assert_eq!(
            run(
                &["--score", "relevance", "--lines"],
                "a\nccc\nbb\n",
                Arc::<ScriptedProvider>::clone(&provider)
            )
            .await
            .stdout,
            "3.00\tccc\n1.00\tbb\n0.00\ta\n"
        );
        assert_eq!(
            run(
                &["--true", "relevant", "--lines"],
                "low\nhigh\nmid\n",
                Arc::<ScriptedProvider>::clone(&provider)
            )
            .await
            .stdout,
            "0.90\thigh\n0.50\tmid\n0.10\tlow\n"
        );
        assert_eq!(
            run(
                &["--true", "relevant", "--lines", "--threshold", "0.5"],
                "low\nhigh\nmid\n",
                provider
            )
            .await
            .stdout,
            "0.90\thigh\n0.50\tmid\n"
        );
    }

    #[tokio::test]
    async fn spec_runs_all_questions_over_stdin_and_allows_commas_in_labels() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spec.json");
        std::fs::write(
            &path,
            r#"[{"question":"Which?","choices":["a, b","c"]},{"true":"Python","threshold":0.9},{"score":"severity"}]"#,
        )?;
        let result = run(
            &["--spec", &path.to_string_lossy()],
            "text",
            fake("a, b", 0.93),
        )
        .await;
        assert_eq!(result.code, 0, "{}", result.stderr);
        let answers: Vec<Value> = result.stdout.lines().map(parsed).collect();
        assert_eq!(answers.len(), 3);
        assert_eq!(answers[0]["question"], "Which?");
        assert_eq!(answers[0]["choice"], "a, b");
        assert_eq!(answers[0]["confidence"], 0.93);
        assert_eq!(
            answers[0]["options"],
            json!([{ "label": "a, b", "probability": 0.93 }, { "label": "c", "probability": 0.07 }])
        );
        assert_eq!(
            answers[1],
            json!({ "question": "Python", "probability": 0.91, "choice": "true" })
        );
        assert_eq!(answers[2]["score"], 2.5);
        Ok(())
    }

    #[tokio::test]
    async fn json_uses_decision_events_with_stdin_identity_and_line_data() {
        let result = run(
            &["q", "--choices", "yes,no", "--json"],
            "text",
            fake("yes", 0.93),
        )
        .await;
        let event = parsed(&result.stdout);
        assert_eq!(event["type"], "decision");
        assert_eq!(event["turn"], 0);
        assert_eq!(event["runId"].as_str().map(str::len), Some(36));
        assert!(
            event["timestamp"]
                .as_str()
                .is_some_and(|text| text.ends_with('Z') && text.len() == 24)
        );
        assert!(event["elapsedMs"].is_u64());
        assert_eq!(event["data"]["choice"], "yes");
        assert_eq!(event["data"]["confidence"], 0.93);
        assert_eq!(event["data"]["field"], "stdin");
        assert_eq!(event["data"]["model"], "fake");
        let truth = run(&["--true", "error", "--json"], "text", fake("yes", 0.93)).await;
        assert_eq!(parsed(&truth.stdout)["data"]["probability"], 0.91);
        let lines = run(
            &["--score", "clear", "--lines", "--json"],
            "alpha\nbeta\n",
            fake("yes", 0.93),
        )
        .await;
        let events: Vec<Value> = lines.stdout.lines().map(parsed).collect();
        assert_eq!(events.len(), 2);
        for (event, line) in events.iter().zip(["alpha", "beta"]) {
            assert_eq!(event.as_object().map(|object| object.len()), Some(6));
            assert_eq!(event["data"]["line"], line);
        }
    }

    #[tokio::test]
    async fn bad_arguments_exit_125_with_no_stdout_and_a_reason() {
        let cases: &[&[&str]] = &[
            &["q", "--choices", "only"],
            &["q"],
            &[],
            &["--true", "x", "--score", "y"],
            &["q", "--choices", "a,b", "--lines"],
            &["--true", "x", "--threshold", "2"],
            &["--true", "x", "--bogus"],
            &["q", "--choices", "a,a"],
            &["q", "--choices", "a, "],
            &["--score", "x", "--threshold", "0.5"],
            &["--true", ""],
            &["--score", ""],
            &["--true", "x", "--threshold", ""],
            &["--true", "x", "--threshold", "NaN"],
            &["--true", "x", "--threshold", "-1"],
        ];
        for args in cases {
            let result = run(args, "text", fake("a", 0.93)).await;
            assert_eq!(result.code, FAIL, "{args:?}");
            assert!(result.stdout.is_empty());
            assert!(!result.stderr.trim().is_empty());
        }
        assert!(
            parse_decide_args(&["--score".to_owned(), String::new()])
                .unwrap_err()
                .message()
                .contains("a criterion")
        );
        assert_eq!(
            parse_decide_args(&["--help".to_owned()]).unwrap().mode,
            DecideMode::Help
        );
        let hundred = (0..100)
            .map(|index| format!("c{index}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            run(&["q", "--choices", &hundred], "text", fake("c99", 0.93))
                .await
                .code,
            99
        );
        assert_eq!(
            run(
                &["q", "--choices", &format!("{hundred},c100")],
                "text",
                fake("c99", 0.93)
            )
            .await
            .code,
            FAIL
        );
    }

    #[test]
    fn invalid_specs_are_rejected() {
        for spec in [
            "null",
            "[]",
            "[null]",
            "[1]",
            "[{}]",
            r#"[{"true":"x","score":"y"}]"#,
            r#"[{"choices":["a","b"]}]"#,
            r#"[{"question":"q","choices":[1,2]}]"#,
            r#"[{"true":""}]"#,
            r#"[{"score":""}]"#,
            r#"[{"true":"x","threshold":2}]"#,
        ] {
            assert!(parse_spec(spec).is_err(), "{spec}");
        }
    }

    #[tokio::test]
    async fn provider_failures_exit_125_and_preserve_the_reason() {
        let invalid = run(&["q", "--choices", "yes,no"], "text", fake("maybe", 1.0)).await;
        assert_eq!(invalid.code, FAIL);
        assert!(invalid.stdout.is_empty());
        assert!(
            invalid.stderr.contains("unavailable choice"),
            "{}",
            invalid.stderr
        );
        let failed = run(
            &["q", "--choices", "yes,no"],
            "text",
            ScriptedProvider::failing(ApiError::Connection("connection refused".to_owned())),
        )
        .await;
        assert_eq!(failed.code, FAIL);
        assert!(failed.stderr.contains("connection refused"));
    }

    #[tokio::test]
    async fn oversized_stdin_requires_truncate_and_reports_the_exact_utf8_head() {
        let input = "é".repeat(MAX_GRID_REQUEST_BYTES);
        let refused = run(&["q", "--choices", "yes,no"], &input, fake("yes", 0.93)).await;
        assert_eq!(refused.code, FAIL);
        assert!(refused.stderr.contains("Pass --truncate"));
        let provider = fake("yes", 0.93);
        let result = run(
            &["q", "--choices", "yes,no", "--truncate"],
            &input,
            Arc::<ScriptedProvider>::clone(&provider),
        )
        .await;
        assert_eq!(result.code, 0, "{}", result.stderr);
        let requests = provider.requests();
        let sent = requests[0].0["input"].as_str().unwrap_or_default();
        assert!(sent.len() < MAX_GRID_REQUEST_BYTES);
        assert!(input.starts_with(sent));
        assert_eq!(
            result.stderr,
            format!("input truncated to {} bytes\n", sent.len())
        );
    }
}
