use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::client::{self, ApiError, DecisionProvider};
use crate::error::{Error, Result};
use crate::resources::{RunLimits, RunResourceOptions, RunResources, TokenUsage};
use crate::run_context::{DecisionKind, DecisionPathEntry, PathChoice, RunContext};
use crate::signal::Signal;
use crate::types::{DecisionEventData, DecisionIdentity, DecisionOption, Usage};

const ROUNDING_STEP: f64 = 0.01;
const MAX_DISTRIBUTION_DRIFT: f64 = 0.1;
const MAX_ALTERNATIVES: usize = 4;
pub const NEAR_TIE_GAP: f64 = 0.1;
const NEAR_TIE_EPSILON: f64 = 1e-9;
pub const MAX_WAVE_REQUEST_BYTES: usize = 24_000;
const EVENT_TIMEOUT_MS: u64 = 5_000;

pub type Criteria = IndexMap<String, String>;
pub type JsonObject = Map<String, Value>;
pub type State = JsonObject;
pub type RetryState = fn(&State) -> State;
pub type DecisionSink =
    Arc<dyn Fn(DecisionEventData) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type SkipHook = Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionAlternative {
    pub label: String,
    pub probability: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellChoice {
    pub choice: String,
    pub score: f64,
    pub probabilities: IndexMap<String, f64>,
}

#[derive(Clone, Debug, Default)]
pub struct WaveQuestionSpec {
    pub instruction: String,
    pub criteria: Criteria,
    pub slot: Option<String>,
    pub kind: Option<DecisionKind>,
    pub identity: DecisionIdentity,
    pub answers: Option<IndexMap<String, String>>,
}

#[derive(Clone, Default)]
pub struct WaveRequest {
    pub scope: String,
    pub context: Option<RunContext>,
    pub kind: Option<DecisionKind>,
    pub retry_state: Option<RetryState>,
    pub on_skip: Option<SkipHook>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveAnswer {
    pub choice: String,
    pub decision_id: Option<u64>,
}

#[derive(Clone, Default)]
pub struct PathDecisionRequest {
    pub scope: String,
    pub question_key: String,
    pub kind: Option<DecisionKind>,
    pub context: Option<RunContext>,
    pub answers: Option<IndexMap<String, String>>,
    pub identity: DecisionIdentity,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreResult {
    pub expected: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaveFailure {
    Bisect,
    Fatal,
}

struct Response {
    model: String,
    answers: JsonObject,
    usage: TokenUsage,
}

struct ParsedChoice {
    value: String,
    model: String,
    confidence: f64,
    alternatives: Vec<DecisionAlternative>,
}

struct ParsedWaveChoice {
    choice: String,
    confidence: f64,
    alternatives: Vec<DecisionAlternative>,
}

struct ParsedWave {
    value: IndexMap<String, ParsedWaveChoice>,
    model: String,
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[must_use]
pub fn json_bytes(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.0)
}

#[must_use]
pub fn wave_request_bytes(state: &State, questions: &IndexMap<String, WaveQuestionSpec>) -> usize {
    let asked: JsonObject = questions
        .iter()
        .map(|(key, spec)| {
            (
                key.clone(),
                client::choice_question(&spec.instruction, &spec.criteria),
            )
        })
        .collect();
    json_bytes(&json!({ "state": state, "questions": asked }))
}

fn wave_worst_case(count: usize) -> u64 {
    let count = u64::try_from(count.max(1)).unwrap_or(u64::MAX);
    count + u64::from(count.next_power_of_two().trailing_zeros())
}

#[must_use]
pub fn identity_of(state: &State) -> DecisionIdentity {
    let generation = state.get("generation").and_then(Value::as_object);
    let text = |key: &str| {
        generation
            .and_then(|generation| generation.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    DecisionIdentity {
        field: text("field").or_else(|| {
            state
                .get("field")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        phase: text("phase"),
        slot: text("slot"),
        unit: text("unit"),
        candidate: generation
            .and_then(|generation| generation.get("candidate"))
            .and_then(Value::as_u64),
    }
}

fn options(alternatives: &[DecisionAlternative]) -> Vec<DecisionOption> {
    alternatives
        .iter()
        .map(|alternative| DecisionOption {
            label: alternative.label.clone(),
            probability: alternative.probability,
        })
        .collect()
}

fn exact_keys(value: &JsonObject, allowed: &[&str], message: &str) -> Result<()> {
    if value.len() != allowed.len() || value.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(Error::invalid(message));
    }
    Ok(())
}

fn unit(value: Option<&Value>, message: &str) -> Result<f64> {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() && (0.0..=1.0).contains(&number) => Ok(number),
        _ => Err(Error::invalid(message)),
    }
}

fn count_float(count: usize) -> f64 {
    u32::try_from(count).map_or(f64::from(u32::MAX), f64::from)
}

fn distribution(
    value: Option<&Value>,
    labels: &[&str],
    message: &str,
    item_message: &dyn Fn(&str) -> String,
) -> Result<IndexMap<String, f64>> {
    let Some(map) = value.and_then(Value::as_object) else {
        return Err(Error::invalid(message));
    };
    if map.len() != labels.len() || map.keys().any(|key| !labels.contains(&key.as_str())) {
        return Err(Error::invalid(message));
    }
    let mut probabilities = IndexMap::new();
    let mut total = 0.0;
    for label in labels {
        let probability = unit(map.get(*label), &item_message(label))?;
        probabilities.insert((*label).to_owned(), probability);
        total += probability;
    }
    let tolerance =
        (ROUNDING_STEP * count_float(labels.len()) / 2.0).min(MAX_DISTRIBUTION_DRIFT) + 1e-9;
    if (total - 1.0).abs() > tolerance {
        return Err(Error::invalid(message));
    }
    Ok(probabilities)
}

fn top_alternatives(
    probabilities: &IndexMap<String, f64>,
    rename: &dyn Fn(&str) -> String,
) -> Vec<DecisionAlternative> {
    let mut entries: Vec<(&String, &f64)> = probabilities.iter().collect();
    entries.sort_by(|a, b| b.1.total_cmp(a.1));
    entries
        .into_iter()
        .take(MAX_ALTERNATIVES)
        .map(|(label, probability)| DecisionAlternative {
            label: rename(label),
            probability: *probability,
        })
        .collect()
}

#[must_use]
pub fn is_near_tie(alternatives: &[DecisionAlternative], chosen: &str) -> bool {
    let mut top = f64::NEG_INFINITY;
    let mut second = f64::NEG_INFINITY;
    let mut argmax: Option<&str> = None;
    for alternative in alternatives {
        if alternative.probability > top {
            second = top;
            top = alternative.probability;
            argmax = Some(&alternative.label);
        } else if alternative.probability > second {
            second = alternative.probability;
        }
    }
    let Some(argmax) = argmax else { return false };
    if chosen != argmax {
        return true;
    }
    if second == f64::NEG_INFINITY {
        return false;
    }
    top - second <= NEAR_TIE_GAP + NEAR_TIE_EPSILON
}

fn wave_failure_kind(error: &Error) -> WaveFailure {
    if matches!(
        error,
        Error::Decision {
            bisectable: true,
            ..
        }
    ) {
        WaveFailure::Bisect
    } else {
        WaveFailure::Fatal
    }
}

fn choice_answer<'a>(
    answers: &'a JsonObject,
    key: &str,
    criteria: &Criteria,
    message: &str,
) -> Result<&'a JsonObject> {
    let Some(answer) = answers.get(key).and_then(Value::as_object) else {
        return Err(Error::invalid(message));
    };
    let valid = answer.get("type").and_then(Value::as_str) == Some("choice")
        && answer
            .get("choice")
            .and_then(Value::as_str)
            .is_some_and(|choice| criteria.contains_key(choice));
    if !valid {
        return Err(Error::invalid(message));
    }
    exact_keys(
        answer,
        &["type", "choice", "confidence", "probabilities"],
        message,
    )?;
    Ok(answer)
}

fn check_choice_count(count: usize) -> Result<()> {
    if !(2..=255).contains(&count) {
        return Err(Error::failed("Choice requires 2-255 candidates."));
    }
    Ok(())
}

fn provider_failure(error: &ApiError) -> Error {
    let message = error.to_string();
    let bisectable = error.status() == Some(422)
        || message
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "422")
        || message
            .to_ascii_lowercase()
            .contains("unprocessable entity");
    Error::Decision {
        message,
        bisectable,
    }
}

fn assert_answer_keys(answers: &JsonObject, expected: &[&str]) -> Result<()> {
    exact_keys(
        answers,
        expected,
        "Jev returned unexpected or missing answers.",
    )
}

fn parse_response(response: Value) -> Result<Response> {
    let metadata = "Jev returned invalid response metadata.";
    let Value::Object(mut response) = response else {
        return Err(Error::invalid(metadata));
    };
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    let (Some(model), Some(Value::Object(_)), Some(Value::Object(usage))) =
        (model, response.get("answers"), response.get("usage"))
    else {
        return Err(Error::invalid(metadata));
    };
    exact_keys(&response, &["model", "answers", "usage"], metadata)?;
    let usage_message = "Jev returned invalid usage metadata.";
    exact_keys(usage, &["input_tokens", "output_tokens"], usage_message)?;
    let (Some(input_tokens), Some(output_tokens)) = (
        usage.get("input_tokens").and_then(Value::as_u64),
        usage.get("output_tokens").and_then(Value::as_u64),
    ) else {
        return Err(Error::invalid(usage_message));
    };
    let Some(Value::Object(answers)) = response.remove("answers") else {
        return Err(Error::invalid(metadata));
    };
    Ok(Response {
        model,
        answers,
        usage: TokenUsage {
            input_tokens,
            output_tokens,
        },
    })
}

#[derive(Clone)]
pub struct Decisions {
    provider: Arc<dyn DecisionProvider>,
    resources: RunResources,
    max_requests: u64,
    on_decision: Option<DecisionSink>,
    context: RunContext,
}

impl Decisions {
    #[must_use]
    pub fn new(
        provider: Arc<dyn DecisionProvider>,
        max_requests: u64,
        signal: &Signal,
        concurrency: usize,
        context: RunContext,
        initial_requests: Option<u64>,
    ) -> Self {
        let resources = RunResources::new(RunResourceOptions {
            limits: Some(RunLimits {
                decisions: max_requests,
            }),
            signal: Some(signal.clone()),
            concurrency: Some(concurrency),
            initial: initial_requests.map(|decisions| RunLimits { decisions }),
        });
        Self {
            provider,
            resources,
            max_requests,
            on_decision: None,
            context,
        }
    }

    #[must_use]
    pub fn observe(&self, sink: DecisionSink) -> Self {
        Self {
            on_decision: Some(sink),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn fork(&self, signal: &Signal) -> Self {
        Self {
            resources: self.resources.fork(Some(signal)),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn signal(&self) -> &Signal {
        self.resources.signal()
    }

    #[must_use]
    pub fn run_context(&self) -> &RunContext {
        &self.context
    }

    #[must_use]
    pub fn requests(&self) -> u64 {
        self.resources.snapshot().decisions
    }

    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.requests() >= self.max_requests
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        let usage = self.resources.snapshot().usage;
        Usage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        }
    }

    pub fn throw_if_aborted(&self) -> Result<()> {
        self.resources.throw_if_aborted()
    }

    pub(crate) async fn race<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        self.resources.race(operation).await
    }

    pub fn assert_request_budget(&self, count: u64) -> Result<()> {
        self.resources.assert_available(count).map_err(|error| {
            if error.is_limit() {
                error.with_message(format!("Request budget exhausted ({}).", self.max_requests))
            } else {
                error
            }
        })
    }

    async fn ask(&self, state: &State, questions: JsonObject) -> Result<Response> {
        let input = Value::Object(state.clone());
        let questions = Value::Object(questions);
        let provider = Arc::clone(&self.provider);
        let resources = &self.resources;
        resources
            .execute(|signal| async move {
                let response = match provider.decide(&input, &questions, &signal).await {
                    Ok(response) => response,
                    Err(error) => {
                        resources.throw_if_aborted()?;
                        return Err(provider_failure(&error));
                    }
                };
                resources.throw_if_aborted()?;
                let parsed = parse_response(response)?;
                resources.add_usage(parsed.usage);
                Ok(parsed)
            })
            .await
    }

    async fn emit(&self, data: DecisionEventData) -> Result<()> {
        let Some(sink) = &self.on_decision else {
            return Ok(());
        };
        let pending = sink(data);
        self.resources
            .race(async move {
                tokio::time::timeout(Duration::from_millis(EVENT_TIMEOUT_MS), pending)
                    .await
                    .unwrap_or_else(|_| {
                        Err(Error::failed(format!(
                            "Decision observer did not settle within {EVENT_TIMEOUT_MS}ms."
                        )))
                    })
            })
            .await
    }

    async fn with_token_recovery<T, F, Fut>(
        &self,
        state: &State,
        retry: Option<RetryState>,
        attempt: F,
    ) -> Result<T>
    where
        F: Fn(State) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        match attempt(state.clone()).await {
            Err(error) if retry.is_some() && error.is_max_tokens() => {
                self.throw_if_aborted()?;
                attempt(retry.map_or_else(|| state.clone(), |build| build(state))).await
            }
            other => other,
        }
    }

    async fn ask_choice(
        &self,
        state: &State,
        instructions: &str,
        criteria: &Criteria,
    ) -> Result<ParsedChoice> {
        check_choice_count(criteria.len())?;
        let mut questions = Map::new();
        questions.insert(
            "selection".to_owned(),
            client::choice_question(instructions, criteria),
        );
        let response = self.ask(state, questions).await?;
        assert_answer_keys(&response.answers, &["selection"])?;
        let message = "Jev returned an invalid choice answer.";
        let Some(answer) = response.answers.get("selection").and_then(Value::as_object) else {
            return Err(Error::invalid(message));
        };
        let Some(choice) = answer
            .get("choice")
            .and_then(Value::as_str)
            .filter(|_| answer.get("type").and_then(Value::as_str) == Some("choice"))
        else {
            return Err(Error::invalid(message));
        };
        exact_keys(
            answer,
            &["type", "choice", "confidence", "probabilities"],
            message,
        )?;
        if !criteria.contains_key(choice) {
            return Err(Error::invalid(format!(
                "Jev returned an unavailable choice: {choice}"
            )));
        }
        let labels: Vec<&str> = criteria.keys().map(String::as_str).collect();
        let distribution_message = "Jev returned an invalid choice distribution.";
        let probabilities = distribution(
            answer.get("probabilities"),
            &labels,
            distribution_message,
            &|_| distribution_message.to_owned(),
        )?;
        let confidence = unit(answer.get("confidence"), "Jev returned invalid confidence.")?;
        Ok(ParsedChoice {
            value: choice.to_owned(),
            model: response.model,
            confidence,
            alternatives: top_alternatives(&probabilities, &str::to_owned),
        })
    }

    pub async fn choose(
        &self,
        state: &State,
        instructions: &str,
        criteria: &Criteria,
    ) -> Result<String> {
        self.choose_retry(state, instructions, criteria, None).await
    }

    pub async fn choose_retry(
        &self,
        state: &State,
        instructions: &str,
        criteria: &Criteria,
        retry: Option<RetryState>,
    ) -> Result<String> {
        self.with_token_recovery(state, retry, |candidate| async move {
            let result = self.ask_choice(&candidate, instructions, criteria).await?;
            self.emit(DecisionEventData {
                choice: Some(result.value.clone()),
                confidence: Some(result.confidence),
                model: result.model,
                options: Some(options(&result.alternatives)),
                identity: identity_of(&candidate),
                ..DecisionEventData::default()
            })
            .await?;
            Ok(result.value)
        })
        .await
    }

    pub async fn probability(
        &self,
        state: &State,
        instructions: &str,
        retry: Option<RetryState>,
    ) -> Result<f64> {
        self.with_token_recovery(state, retry, |candidate| async move {
            let mut questions = Map::new();
            questions.insert("verdict".to_owned(), client::noul_question(instructions));
            let response = self.ask(&candidate, questions).await?;
            assert_answer_keys(&response.answers, &["verdict"])?;
            let message = "Jev returned an invalid noul answer.";
            let Some(answer) = response
                .answers
                .get("verdict")
                .and_then(Value::as_object)
                .filter(|answer| answer.get("type").and_then(Value::as_str) == Some("noul"))
            else {
                return Err(Error::invalid(message));
            };
            exact_keys(answer, &["type", "noul"], message)?;
            let value = unit(answer.get("noul"), "Jev returned an invalid noul.")?;
            self.emit(DecisionEventData {
                probability: Some(value),
                model: response.model,
                identity: identity_of(&candidate),
                ..DecisionEventData::default()
            })
            .await?;
            Ok(value)
        })
        .await
    }

    pub async fn score(
        &self,
        state: &State,
        instructions: &str,
        levels: &[String],
        retry: Option<RetryState>,
    ) -> Result<ScoreResult> {
        self.with_token_recovery(state, retry, |candidate| async move {
            if levels.len() < 2 {
                return Err(Error::failed("Score requires at least 2 levels."));
            }
            let mut questions = Map::new();
            questions.insert(
                "rating".to_owned(),
                client::score_question(instructions, levels),
            );
            let response = self.ask(&candidate, questions).await?;
            assert_answer_keys(&response.answers, &["rating"])?;
            let Some(answer) = response
                .answers
                .get("rating")
                .and_then(Value::as_object)
                .filter(|answer| answer.get("type").and_then(Value::as_str) == Some("score"))
            else {
                return Err(Error::invalid("Jev returned an invalid score answer."));
            };
            exact_keys(
                answer,
                &["type", "score", "confidence", "legend", "probabilities"],
                "Jev returned an invalid score answer.",
            )?;
            let labels: Vec<String> = (0..levels.len()).map(|index| index.to_string()).collect();
            let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let legend_message = "Jev returned an invalid score legend.";
            let Some(legend) = answer.get("legend").and_then(Value::as_object) else {
                return Err(Error::invalid(legend_message));
            };
            exact_keys(legend, &label_refs, legend_message)?;
            for (index, level) in levels.iter().enumerate() {
                if legend.get(&index.to_string()).and_then(Value::as_str) != Some(level.as_str()) {
                    return Err(Error::invalid(legend_message));
                }
            }
            let distribution_message = "Jev returned an invalid score distribution.";
            let dist = distribution(
                answer.get("probabilities"),
                &label_refs,
                distribution_message,
                &|_| distribution_message.to_owned(),
            )?;
            let expected: f64 = labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    dist.get(label).copied().unwrap_or_default() * count_float(index)
                })
                .sum();
            let max = count_float(levels.len() - 1);
            match answer.get("score").and_then(Value::as_f64) {
                Some(score) if score.is_finite() && (0.0..=max).contains(&score) => {}
                _ => return Err(Error::invalid("Jev returned an invalid score.")),
            }
            let confidence = unit(answer.get("confidence"), "Jev returned invalid confidence.")?;
            let alternatives = top_alternatives(&dist, &|key| {
                key.parse::<usize>()
                    .ok()
                    .and_then(|index| levels.get(index))
                    .cloned()
                    .unwrap_or_default()
            });
            self.emit(DecisionEventData {
                choice: Some(crate::types::num(expected.round()).to_string()),
                confidence: Some(confidence),
                model: response.model,
                options: Some(options(&alternatives)),
                identity: identity_of(&candidate),
                ..DecisionEventData::default()
            })
            .await?;
            Ok(ScoreResult { expected })
        })
        .await
    }

    async fn ask_many(
        &self,
        state: &State,
        instructions: &IndexMap<String, String>,
        criteria: &Criteria,
    ) -> Result<(IndexMap<String, CellChoice>, String, usize)> {
        if instructions.is_empty() {
            return Err(Error::failed("choose_many requires at least one question."));
        }
        check_choice_count(criteria.len())?;
        let questions: JsonObject = instructions
            .iter()
            .map(|(key, text)| (key.clone(), client::choice_question(text, criteria)))
            .collect();
        let response = self.ask(state, questions).await?;
        let keys: Vec<&str> = instructions.keys().map(String::as_str).collect();
        assert_answer_keys(&response.answers, &keys)?;
        let labels: Vec<&str> = criteria.keys().map(String::as_str).collect();
        let mut value = IndexMap::new();
        for key in &keys {
            let message = format!("Jev returned an invalid or missing cell choice: {key}");
            let answer = choice_answer(&response.answers, key, criteria, &message)?;
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let probabilities = distribution(
                answer.get("probabilities"),
                &labels,
                &format!("Jev returned an invalid character distribution: {key}"),
                &|label| {
                    format!(
                        "Jev returned an invalid or missing character probability: {key}.{label}"
                    )
                },
            )?;
            unit(
                answer.get("confidence"),
                &format!("Jev returned invalid confidence for: {key}"),
            )?;
            let score = probabilities.get(&choice).copied().unwrap_or_default();
            value.insert(
                (*key).to_owned(),
                CellChoice {
                    choice,
                    score,
                    probabilities,
                },
            );
        }
        Ok((value, response.model, keys.len()))
    }

    pub fn choose_many<'a>(
        &'a self,
        state: &'a State,
        instructions: IndexMap<String, String>,
        criteria: &'a Criteria,
    ) -> BoxFuture<'a, Result<IndexMap<String, CellChoice>>> {
        Box::pin(async move {
            match self.ask_many(state, &instructions, criteria).await {
                Ok((value, model, questions)) => {
                    self.emit(DecisionEventData {
                        questions: Some(u64::try_from(questions).unwrap_or(u64::MAX)),
                        model,
                        ..DecisionEventData::default()
                    })
                    .await?;
                    Ok(value)
                }
                Err(error) if error.is_max_tokens() && instructions.len() >= 2 => {
                    self.throw_if_aborted()?;
                    let middle = instructions.len().div_ceil(2);
                    let mut first = instructions;
                    let second = first.split_off(middle);
                    let (left, right) = futures_util::future::join(
                        self.choose_many(state, first, criteria),
                        self.choose_many(state, second, criteria),
                    )
                    .await;
                    let mut merged = left?;
                    merged.extend(right?);
                    Ok(merged)
                }
                Err(error) => Err(error),
            }
        })
    }

    pub async fn choose_with_alternatives(
        &self,
        state: &State,
        instructions: &str,
        criteria: &Criteria,
        request: &PathDecisionRequest,
    ) -> Result<PathChoice> {
        let context = request.context.as_ref().unwrap_or(&self.context);
        let result = self.ask_choice(state, instructions, criteria).await?;
        let near_tie = is_near_tie(&result.alternatives, &result.value);
        let decision_id = context.allocate_decision_id()?;
        let identity = identity_of(state).merge(&request.identity);
        let answer = request
            .answers
            .as_ref()
            .and_then(|answers| answers.get(&result.value).cloned());
        context.record_decision(
            &request.scope,
            DecisionPathEntry {
                decision_id,
                question_key: request.question_key.clone(),
                identity: identity.clone(),
                chosen: result.value.clone(),
                alternatives: result.alternatives.clone(),
                near_tie,
                kind: request.kind.unwrap_or(DecisionKind::Structural),
                answer,
                answers: request.answers.clone(),
            },
        )?;
        self.emit(DecisionEventData {
            choice: Some(result.value.clone()),
            confidence: Some(result.confidence),
            model: result.model,
            options: Some(options(&result.alternatives)),
            decision_id: Some(decision_id),
            near_tie: Some(near_tie),
            identity,
            ..DecisionEventData::default()
        })
        .await?;
        Ok(PathChoice {
            choice: result.value,
            decision_id,
        })
    }

    async fn ask_wave(
        &self,
        state: &State,
        questions: &[(String, WaveQuestionSpec)],
    ) -> Result<ParsedWave> {
        if questions.is_empty() {
            return Err(Error::failed("choose_wave requires at least one question."));
        }
        for (_, spec) in questions {
            check_choice_count(spec.criteria.len())?;
        }
        let asked: JsonObject = questions
            .iter()
            .map(|(key, spec)| {
                (
                    key.clone(),
                    client::choice_question(&spec.instruction, &spec.criteria),
                )
            })
            .collect();
        let response = self.ask(state, asked).await?;
        let keys: Vec<&str> = questions.iter().map(|(key, _)| key.as_str()).collect();
        assert_answer_keys(&response.answers, &keys)?;
        let mut value = IndexMap::new();
        for (key, spec) in questions {
            let message = format!("Jev returned an invalid or missing wave choice: {key}");
            let answer = choice_answer(&response.answers, key, &spec.criteria, &message)?;
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let labels: Vec<&str> = spec.criteria.keys().map(String::as_str).collect();
            let probabilities = distribution(
                answer.get("probabilities"),
                &labels,
                &format!("Jev returned an invalid wave distribution: {key}"),
                &|label| {
                    format!("Jev returned an invalid or missing wave probability: {key}.{label}")
                },
            )?;
            let confidence = unit(
                answer.get("confidence"),
                &format!("Jev returned invalid confidence for: {key}"),
            )?;
            let alternatives = top_alternatives(&probabilities, &str::to_owned);
            value.insert(
                key.clone(),
                ParsedWaveChoice {
                    choice,
                    confidence,
                    alternatives,
                },
            );
        }
        Ok(ParsedWave {
            value,
            model: response.model,
        })
    }

    pub async fn choose_wave(
        &self,
        state: &State,
        questions: &IndexMap<String, WaveQuestionSpec>,
        request: &WaveRequest,
    ) -> Result<IndexMap<String, WaveAnswer>> {
        let context = request
            .context
            .clone()
            .unwrap_or_else(|| self.context.clone());
        let mut answers = IndexMap::new();
        let mut queued = Vec::new();
        for (key, spec) in questions {
            let mut labels = spec.criteria.keys();
            let (Some(first), second) = (labels.next(), labels.next()) else {
                return Err(Error::failed(format!(
                    "No valid labels for wave question {key}."
                )));
            };
            if second.is_none() {
                answers.insert(
                    key.clone(),
                    WaveAnswer {
                        choice: first.clone(),
                        decision_id: None,
                    },
                );
                continue;
            }
            if context.is_wave_shape_blacklisted(key)? {
                let answer = self
                    .ask_wave_question(state, key, spec, request, &context)
                    .await?;
                answers.insert(key.clone(), answer);
                continue;
            }
            queued.push((key.clone(), spec.clone()));
        }
        self.send_wave(state, queued, request, &context, &mut answers)
            .await?;
        Ok(answers)
    }

    fn send_wave<'a>(
        &'a self,
        state: &'a State,
        part: Vec<(String, WaveQuestionSpec)>,
        request: &'a WaveRequest,
        context: &'a RunContext,
        answers: &'a mut IndexMap<String, WaveAnswer>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if part.is_empty() {
                return Ok(());
            }
            let chunks = split_wave(state, part)?;
            if chunks.len() > 1 {
                for chunk in chunks {
                    self.send_wave(state, chunk, request, context, answers)
                        .await?;
                }
                return Ok(());
            }
            let Some(part) = chunks.into_iter().next() else {
                return Ok(());
            };
            self.assert_request_budget(wave_worst_case(part.len()))?;
            let wave_id = context.allocate_wave_id()?;
            let result = match self.attempt_wave(state, &part, request).await {
                Ok(result) => result,
                Err(error) if wave_failure_kind(&error) == WaveFailure::Bisect => {
                    if part.len() > 1 {
                        let middle = part.len().div_ceil(2);
                        let mut first = part;
                        let second = first.split_off(middle);
                        self.send_wave(state, first, request, context, answers)
                            .await?;
                        return self
                            .send_wave(state, second, request, context, answers)
                            .await;
                    }
                    let Some((key, spec)) = part.into_iter().next() else {
                        return Ok(());
                    };
                    let detail = error.message().to_owned();
                    context.record_wave_bisection(&key)?;
                    if let Some(hook) = &request.on_skip {
                        hook(key.clone(), detail).await?;
                    }
                    let answer = self.ask_wave_question(state, &key, &spec, request, context).await.map_err(|fallback| {
                        Error::invalid(format!(
                            "Wave question {key} was skipped after a provider rejection and its single-question fallback failed: {}",
                            fallback.message()
                        ))
                    })?;
                    answers.insert(key, answer);
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            for (key, spec) in &part {
                let Some(cell) = result.value.get(key) else {
                    return Err(Error::invalid(format!(
                        "The wave did not answer question {key}."
                    )));
                };
                let slot = spec
                    .slot
                    .clone()
                    .or_else(|| spec.identity.slot.clone())
                    .unwrap_or_else(|| key.clone());
                let identity = identity_of(state)
                    .merge(&spec.identity.merge(&DecisionIdentity::slot(slot.clone())));
                let near_tie = is_near_tie(&cell.alternatives, &cell.choice);
                let decision_id = context.allocate_decision_id()?;
                let answer = spec
                    .answers
                    .as_ref()
                    .and_then(|answers| answers.get(&cell.choice).cloned());
                context.record_decision(
                    &request.scope,
                    DecisionPathEntry {
                        decision_id,
                        question_key: slot,
                        identity: identity.clone(),
                        chosen: cell.choice.clone(),
                        alternatives: cell.alternatives.clone(),
                        near_tie,
                        kind: spec
                            .kind
                            .or(request.kind)
                            .unwrap_or(DecisionKind::Structural),
                        answer,
                        answers: spec.answers.clone(),
                    },
                )?;
                answers.insert(
                    key.clone(),
                    WaveAnswer {
                        choice: cell.choice.clone(),
                        decision_id: Some(decision_id),
                    },
                );
                self.emit(DecisionEventData {
                    choice: Some(cell.choice.clone()),
                    confidence: Some(cell.confidence),
                    model: result.model.clone(),
                    options: Some(options(&cell.alternatives)),
                    decision_id: Some(decision_id),
                    wave: Some(wave_id),
                    near_tie: Some(near_tie),
                    identity,
                    ..DecisionEventData::default()
                })
                .await?;
            }
            Ok(())
        })
    }

    async fn attempt_wave(
        &self,
        state: &State,
        questions: &[(String, WaveQuestionSpec)],
        request: &WaveRequest,
    ) -> Result<ParsedWave> {
        match self.ask_wave(state, questions).await {
            Err(error) if error.is_max_tokens() => match request.retry_state {
                Some(build) => {
                    self.throw_if_aborted()?;
                    self.ask_wave(&build(state), questions).await
                }
                None => Err(error),
            },
            other => other,
        }
    }

    async fn ask_wave_question(
        &self,
        state: &State,
        key: &str,
        spec: &WaveQuestionSpec,
        request: &WaveRequest,
        context: &RunContext,
    ) -> Result<WaveAnswer> {
        let slot = spec
            .slot
            .clone()
            .or_else(|| spec.identity.slot.clone())
            .unwrap_or_else(|| key.to_owned());
        let choice = self
            .choose_with_alternatives(
                state,
                &spec.instruction,
                &spec.criteria,
                &PathDecisionRequest {
                    scope: request.scope.clone(),
                    question_key: slot.clone(),
                    kind: spec.kind.or(request.kind),
                    context: Some(context.clone()),
                    answers: spec.answers.clone(),
                    identity: spec.identity.merge(&DecisionIdentity::slot(slot)),
                },
            )
            .await?;
        Ok(WaveAnswer {
            choice: choice.choice,
            decision_id: Some(choice.decision_id),
        })
    }
}

fn split_wave(
    state: &State,
    part: Vec<(String, WaveQuestionSpec)>,
) -> Result<Vec<Vec<(String, WaveQuestionSpec)>>> {
    let framing = json_bytes(&json!({ "state": state, "questions": {} }));
    let mut chunks = Vec::new();
    let mut current: Vec<(String, WaveQuestionSpec)> = Vec::new();
    let mut bytes = framing;
    for (key, spec) in part {
        let entry = json_bytes(
            &json!({ key.clone(): client::choice_question(&spec.instruction, &spec.criteria) }),
        ) - 2;
        if !current.is_empty() && bytes + entry + 1 > MAX_WAVE_REQUEST_BYTES {
            chunks.push(std::mem::take(&mut current));
            bytes = framing;
        }
        bytes += entry + usize::from(!current.is_empty());
        if bytes > MAX_WAVE_REQUEST_BYTES {
            return Err(Error::limit(format!(
                "Wave question {key} exceeds the safe request size ({MAX_WAVE_REQUEST_BYTES} bytes); the request was not sent."
            )));
        }
        current.push((key, spec));
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use indexmap::IndexMap;
    use serde_json::json;

    use super::{
        DecisionAlternative, Decisions, State, WaveQuestionSpec, WaveRequest, is_near_tie,
    };
    use crate::client::ApiError;
    use crate::run_context::RunContext;
    use crate::signal::Signal;
    use crate::testing::{ScriptedProvider, choice_answer, criteria, response};
    use crate::types::DecisionEventData;

    fn decisions(
        provider: Arc<ScriptedProvider>,
    ) -> (Decisions, Arc<Mutex<Vec<DecisionEventData>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let decisions = Decisions::new(provider, 20, &Signal::never(), 4, RunContext::new(), None)
            .observe(Arc::new(move |event| {
                if let Ok(mut events) = sink.lock() {
                    events.push(event);
                }
                Box::pin(async { Ok(()) })
            }));
        (decisions, events)
    }

    fn spec(instruction: &str, labels: &[(&str, &str)]) -> WaveQuestionSpec {
        WaveQuestionSpec {
            instruction: instruction.into(),
            criteria: criteria(labels),
            ..WaveQuestionSpec::default()
        }
    }

    #[tokio::test]
    async fn waves_record_paths_and_bisect_rejected_questions() {
        let provider = ScriptedProvider::responder(Box::new(|_, questions| {
            let keys: Vec<&String> = questions
                .as_object()
                .map(|map| map.keys().collect())
                .unwrap_or_default();
            if keys.len() > 1 {
                return Err(ApiError::Status {
                    status: 422,
                    message: "422 too many".into(),
                });
            }
            if questions.get("selection").is_some() {
                return Ok(response(
                    json!({ "selection": choice_answer("y", &[("x", 0.4), ("y", 0.6)]) }),
                ));
            }
            let key = keys.first().map(|key| (*key).clone()).unwrap_or_default();
            Ok(response(
                json!({ key: choice_answer("x", &[("x", 0.9), ("y", 0.1)]) }),
            ))
        }));
        let (decisions, events) = decisions(Arc::clone(&provider));
        let mut questions = IndexMap::new();
        questions.insert("a".to_owned(), spec("one", &[("x", "X"), ("y", "Y")]));
        questions.insert("b".to_owned(), spec("two", &[("x", "X"), ("y", "Y")]));
        questions.insert("fixed".to_owned(), spec("only", &[("z", "Z")]));
        let request = WaveRequest {
            scope: "s".into(),
            ..WaveRequest::default()
        };
        let answers = decisions
            .choose_wave(&State::new(), &questions, &request)
            .await
            .unwrap_or_default();
        assert_eq!(answers["a"].choice, "x");
        assert_eq!(answers["b"].choice, "x");
        assert_eq!(answers["fixed"].decision_id, None);
        assert_eq!(
            decisions
                .run_context()
                .path_for("s")
                .map(|path| path.len())
                .unwrap_or_default(),
            2
        );
        assert_eq!(provider.calls(), 3);
        let recorded = events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default();
        assert_eq!(recorded.len(), 2);
        assert!(recorded.iter().all(|event| event.wave.is_some()));
    }

    #[tokio::test]
    async fn choose_emits_identity_from_generation_state() {
        let provider = ScriptedProvider::new(vec![response(
            json!({ "selection": choice_answer("b", &[("a", 0.3), ("b", 0.7)]) }),
        )]);
        let (decisions, events) = decisions(provider);
        let state: State = serde_json::from_value(
            json!({ "generation": { "field": "content", "phase": "ast", "slot": "value" } }),
        )
        .unwrap_or_default();
        let picked = decisions
            .choose(&state, "pick", &criteria(&[("a", "A"), ("b", "B")]))
            .await
            .unwrap_or_default();
        assert_eq!(picked, "b");
        let recorded = events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default();
        assert_eq!(recorded[0].identity.field.as_deref(), Some("content"));
        assert_eq!(recorded[0].identity.slot.as_deref(), Some("value"));
        assert_eq!(decisions.requests(), 1);
    }

    #[tokio::test]
    async fn choice_rejects_missing_extra_and_non_normalized_distributions() {
        let cases = [
            json!({ "selection": choice_answer("a", &[("a", 1.0)]) }),
            json!({ "selection": choice_answer("a", &[("a", 0.5), ("b", 0.2), ("c", 0.3)]) }),
            json!({ "selection": choice_answer("a", &[("a", 0.5), ("b", 0.1)]) }),
            json!({ "selection": choice_answer("z", &[("a", 0.5), ("b", 0.5)]) }),
            json!({ "selection": choice_answer("a", &[("a", 0.5), ("b", 0.5)]), "extra": {} }),
        ];
        for case in cases {
            let provider = ScriptedProvider::new(vec![response(case)]);
            let (decisions, _) = decisions(provider);
            let error = decisions
                .choose(&State::new(), "pick", &criteria(&[("a", "A"), ("b", "B")]))
                .await
                .unwrap_err();
            assert!(error.is_decision(), "{error}");
        }
        let drift = ScriptedProvider::new(vec![response(
            json!({ "selection": choice_answer("a", &[("a", 0.33), ("b", 0.33), ("c", 0.33)]) }),
        )]);
        let (decisions, _) = decisions(drift);
        decisions
            .choose(
                &State::new(),
                "pick",
                &criteria(&[("a", "A"), ("b", "B"), ("c", "C")]),
            )
            .await
            .unwrap();
    }

    #[test]
    fn near_tie_uses_the_inclusive_gap_and_argmax_deviation() {
        let alternatives = |a: f64, b: f64| {
            vec![
                DecisionAlternative {
                    label: "a".into(),
                    probability: a,
                },
                DecisionAlternative {
                    label: "b".into(),
                    probability: b,
                },
            ]
        };
        assert!(is_near_tie(&alternatives(0.55, 0.45), "a"));
        assert!(!is_near_tie(&alternatives(0.6, 0.4), "a"));
        assert!(is_near_tie(&alternatives(0.9, 0.1), "b"));
        assert!(!is_near_tie(&[], "a"));
    }
}
