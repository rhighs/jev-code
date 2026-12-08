use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::client::{self, ApiError, DecisionProvider};
use crate::error::{Error, Evidence, ResourceKind, Result};
use crate::resources::{RunResourceOptions, RunResources, TokenUsage};
use crate::signal::Signal;

const ROUNDING_STEP: f64 = 0.01;
const MAX_DISTRIBUTION_DRIFT: f64 = 0.1;
const MAX_ALTERNATIVES: usize = 4;
pub const NEAR_TIE_GAP: f64 = 0.1;
const NEAR_TIE_EPSILON: f64 = 1e-9;
const DEFAULT_EVENT_TIMEOUT_MS: u64 = 5_000;

pub type Criteria = IndexMap<String, String>;
pub type JsonObject = Map<String, Value>;

#[derive(Clone, Debug, PartialEq)]
pub struct DecisionAlternative {
    pub label: String,
    pub probability: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceDecision {
    pub value: String,
    pub model: String,
    pub usage: TokenUsage,
    pub confidence: f64,
    pub probability: f64,
    pub alternatives: Vec<DecisionAlternative>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProbabilityDecision {
    pub value: f64,
    pub model: String,
    pub usage: TokenUsage,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreDecision {
    pub expected: f64,
    pub probabilities: Vec<f64>,
    pub model: String,
    pub usage: TokenUsage,
    pub confidence: f64,
    pub alternatives: Vec<DecisionAlternative>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellChoice {
    pub choice: String,
    pub score: f64,
    pub probabilities: IndexMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManyChoiceDecision {
    pub value: IndexMap<String, CellChoice>,
    pub model: String,
    pub usage: TokenUsage,
    pub questions: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaveQuestion {
    pub instruction: String,
    pub criteria: Criteria,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaveChoice {
    pub choice: String,
    pub confidence: f64,
    pub score: f64,
    pub probabilities: IndexMap<String, f64>,
    pub alternatives: Vec<DecisionAlternative>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaveDecision {
    pub value: IndexMap<String, WaveChoice>,
    pub model: String,
    pub usage: TokenUsage,
    pub questions: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DecisionResult {
    Choice(ChoiceDecision),
    Probability(ProbabilityDecision),
    Score(ScoreDecision),
    ManyChoice(ManyChoiceDecision),
    Wave(WaveDecision),
}

impl DecisionResult {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Choice(_) => "choice",
            Self::Probability(_) => "probability",
            Self::Score(_) => "score",
            Self::ManyChoice(_) => "many-choice",
            Self::Wave(_) => "wave",
        }
    }

    #[must_use]
    pub fn model(&self) -> &str {
        match self {
            Self::Choice(result) => &result.model,
            Self::Probability(result) => &result.model,
            Self::Score(result) => &result.model,
            Self::ManyChoice(result) => &result.model,
            Self::Wave(result) => &result.model,
        }
    }

    #[must_use]
    pub fn usage(&self) -> TokenUsage {
        match self {
            Self::Choice(result) => result.usage,
            Self::Probability(result) => result.usage,
            Self::Score(result) => result.usage,
            Self::ManyChoice(result) => result.usage,
            Self::Wave(result) => result.usage,
        }
    }
}

pub type Observer = Arc<dyn Fn(DecisionResult) -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SessionOptions {
    pub resources: RunResourceOptions,
    pub on_decision: Option<Observer>,
    pub event_timeout_ms: Option<u64>,
}

#[derive(Clone)]
pub struct DecisionSession {
    provider: Arc<dyn DecisionProvider>,
    resources: RunResources,
    on_decision: Option<Observer>,
    event_timeout_ms: u64,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid(message)
}

fn exact_keys(value: &JsonObject, allowed: &[&str], message: &str) -> Result<()> {
    if value.len() != allowed.len() || value.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(message));
    }
    Ok(())
}

fn unit(value: Option<&Value>, message: &str) -> Result<f64> {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() && (0.0..=1.0).contains(&number) => Ok(number),
        _ => Err(invalid(message)),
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
        return Err(invalid(message));
    };
    if map.len() != labels.len() || map.keys().any(|key| !labels.contains(&key.as_str())) {
        return Err(invalid(message));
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
        return Err(invalid(message));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveFailure {
    Bisect,
    Fatal,
}

#[must_use]
pub fn wave_failure_kind(error: &Error) -> WaveFailure {
    let Error::Decision { evidence, message } = error else {
        return WaveFailure::Fatal;
    };
    match evidence {
        Evidence::InvalidResponse { .. }
        | Evidence::ProviderFailure {
            status: Some(422), ..
        } => WaveFailure::Bisect,
        _ if message
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "422")
            || message
                .to_ascii_lowercase()
                .contains("unprocessable entity") =>
        {
            WaveFailure::Bisect
        }
        _ => WaveFailure::Fatal,
    }
}

fn choice_answer<'a>(
    answers: &'a JsonObject,
    key: &str,
    criteria: &Criteria,
    message: &str,
) -> Result<&'a JsonObject> {
    let Some(answer) = answers.get(key).and_then(Value::as_object) else {
        return Err(invalid(message));
    };
    let valid = answer.get("type").and_then(Value::as_str) == Some("choice")
        && answer
            .get("choice")
            .and_then(Value::as_str)
            .is_some_and(|choice| criteria.contains_key(choice));
    if !valid {
        return Err(invalid(message));
    }
    exact_keys(
        answer,
        &["type", "choice", "confidence", "probabilities"],
        message,
    )?;
    Ok(answer)
}

fn criteria_value(criteria: &Criteria) -> JsonObject {
    criteria
        .iter()
        .map(|(key, text)| (key.clone(), Value::String(text.clone())))
        .collect()
}

fn check_choice_count(count: usize) -> Result<()> {
    if !(2..=255).contains(&count) {
        return Err(Error::failed("Choice requires 2-255 candidates."));
    }
    Ok(())
}

fn non_finite(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_none_or(|float| !float.is_finite()),
        Value::Array(items) => items.iter().any(non_finite),
        Value::Object(map) => map.values().any(non_finite),
        _ => false,
    }
}

struct Response {
    model: String,
    answers: JsonObject,
    usage: TokenUsage,
}

impl DecisionSession {
    #[must_use]
    pub fn new(provider: Arc<dyn DecisionProvider>, options: SessionOptions) -> Self {
        Self {
            provider,
            resources: RunResources::new(options.resources),
            on_decision: options.on_decision,
            event_timeout_ms: options
                .event_timeout_ms
                .unwrap_or(DEFAULT_EVENT_TIMEOUT_MS)
                .max(1),
        }
    }

    #[must_use]
    pub fn resources(&self) -> &RunResources {
        &self.resources
    }

    #[must_use]
    pub fn signal(&self) -> &Signal {
        self.resources.signal()
    }

    #[must_use]
    pub fn fork(&self, signal: Option<&Signal>) -> Self {
        self.rebind(self.resources.fork(signal))
    }

    #[must_use]
    pub fn rebind(&self, resources: RunResources) -> Self {
        Self {
            provider: Arc::clone(&self.provider),
            resources,
            on_decision: self.on_decision.clone(),
            event_timeout_ms: self.event_timeout_ms,
        }
    }

    #[must_use]
    pub fn observe(&self, observer: Observer) -> Self {
        let combined: Observer = match &self.on_decision {
            None => observer,
            Some(previous) => {
                let previous = Arc::clone(previous);
                Arc::new(move |result: DecisionResult| {
                    let first = previous(result.clone());
                    let second = observer(result);
                    Box::pin(async move {
                        let (a, b) = futures_util::future::join(first, second).await;
                        a.and(b)
                    })
                })
            }
        };
        Self {
            on_decision: Some(combined),
            ..self.clone()
        }
    }

    pub async fn choose(
        &self,
        state: &JsonObject,
        instructions: &str,
        criteria: &Criteria,
    ) -> Result<ChoiceDecision> {
        check_choice_count(criteria.len())?;
        let mut questions = Map::new();
        questions.insert(
            "selection".to_owned(),
            client::choice(instructions, &criteria_value(criteria)),
        );
        let response = self.ask(state, questions).await?;
        assert_answer_keys(&response.answers, &["selection"])?;
        let message = "Jev returned an invalid choice answer.";
        let Some(answer) = response.answers.get("selection").and_then(Value::as_object) else {
            return Err(invalid(message));
        };
        let Some(choice) = answer
            .get("choice")
            .and_then(Value::as_str)
            .filter(|_| answer.get("type").and_then(Value::as_str) == Some("choice"))
        else {
            return Err(invalid(message));
        };
        exact_keys(
            answer,
            &["type", "choice", "confidence", "probabilities"],
            message,
        )?;
        if !criteria.contains_key(choice) {
            return Err(invalid(format!(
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
        let result = ChoiceDecision {
            value: choice.to_owned(),
            probability: probabilities.get(choice).copied().unwrap_or_default(),
            alternatives: top_alternatives(&probabilities, &str::to_owned),
            confidence,
            model: response.model,
            usage: response.usage,
        };
        self.notify(DecisionResult::Choice(result.clone())).await?;
        Ok(result)
    }

    pub async fn probability(
        &self,
        state: &JsonObject,
        instructions: &str,
    ) -> Result<ProbabilityDecision> {
        let mut questions = Map::new();
        questions.insert("verdict".to_owned(), client::noul(instructions));
        let response = self.ask(state, questions).await?;
        assert_answer_keys(&response.answers, &["verdict"])?;
        let message = "Jev returned an invalid noul answer.";
        let Some(answer) = response
            .answers
            .get("verdict")
            .and_then(Value::as_object)
            .filter(|answer| answer.get("type").and_then(Value::as_str) == Some("noul"))
        else {
            return Err(invalid(message));
        };
        exact_keys(answer, &["type", "noul"], message)?;
        let value = unit(answer.get("noul"), "Jev returned an invalid noul.")?;
        let result = ProbabilityDecision {
            value,
            model: response.model,
            usage: response.usage,
        };
        self.notify(DecisionResult::Probability(result.clone()))
            .await?;
        Ok(result)
    }

    pub async fn score(
        &self,
        state: &JsonObject,
        instructions: &str,
        levels: &[String],
    ) -> Result<ScoreDecision> {
        if levels.len() < 2 {
            return Err(Error::failed("Score requires at least 2 levels."));
        }
        let mut questions = Map::new();
        questions.insert("rating".to_owned(), client::score(instructions, levels));
        let response = self.ask(state, questions).await?;
        assert_answer_keys(&response.answers, &["rating"])?;
        let Some(answer) = response
            .answers
            .get("rating")
            .and_then(Value::as_object)
            .filter(|answer| answer.get("type").and_then(Value::as_str) == Some("score"))
        else {
            return Err(invalid("Jev returned an invalid score answer."));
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
            return Err(invalid(legend_message));
        };
        exact_keys(legend, &label_refs, legend_message)?;
        for (index, level) in levels.iter().enumerate() {
            if legend.get(&index.to_string()).and_then(Value::as_str) != Some(level.as_str()) {
                return Err(invalid(legend_message));
            }
        }
        let distribution_message = "Jev returned an invalid score distribution.";
        let distribution = distribution(
            answer.get("probabilities"),
            &label_refs,
            distribution_message,
            &|_| distribution_message.to_owned(),
        )?;
        let probabilities: Vec<f64> = labels
            .iter()
            .map(|label| distribution.get(label).copied().unwrap_or_default())
            .collect();
        let expected = probabilities
            .iter()
            .enumerate()
            .map(|(index, probability)| probability * count_float(index))
            .sum();
        let max = count_float(levels.len() - 1);
        match answer.get("score").and_then(Value::as_f64) {
            Some(score) if score.is_finite() && (0.0..=max).contains(&score) => {}
            _ => return Err(invalid("Jev returned an invalid score.")),
        }
        let confidence = unit(answer.get("confidence"), "Jev returned invalid confidence.")?;
        let alternatives = top_alternatives(&distribution, &|key| {
            key.parse::<usize>()
                .ok()
                .and_then(|index| levels.get(index))
                .cloned()
                .unwrap_or_default()
        });
        let result = ScoreDecision {
            expected,
            probabilities,
            confidence,
            alternatives,
            model: response.model,
            usage: response.usage,
        };
        self.notify(DecisionResult::Score(result.clone())).await?;
        Ok(result)
    }

    pub async fn choose_many(
        &self,
        state: &JsonObject,
        instructions: &IndexMap<String, String>,
        criteria: &Criteria,
    ) -> Result<ManyChoiceDecision> {
        if instructions.is_empty() {
            return Err(Error::failed("chooseMany requires at least one question."));
        }
        check_choice_count(criteria.len())?;
        let criteria_json = criteria_value(criteria);
        let questions: JsonObject = instructions
            .iter()
            .map(|(key, text)| (key.clone(), client::choice(text, &criteria_json)))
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
        let result = ManyChoiceDecision {
            value,
            model: response.model,
            usage: response.usage,
            questions: keys.len(),
        };
        self.notify(DecisionResult::ManyChoice(result.clone()))
            .await?;
        Ok(result)
    }

    pub async fn choose_wave(
        &self,
        state: &JsonObject,
        questions: &IndexMap<String, WaveQuestion>,
    ) -> Result<WaveDecision> {
        if questions.is_empty() {
            return Err(Error::failed("chooseWave requires at least one question."));
        }
        for question in questions.values() {
            check_choice_count(question.criteria.len())?;
        }
        let asked: JsonObject = questions
            .iter()
            .map(|(key, question)| {
                (
                    key.clone(),
                    client::choice(&question.instruction, &criteria_value(&question.criteria)),
                )
            })
            .collect();
        let response = self.ask(state, asked).await?;
        let keys: Vec<&str> = questions.keys().map(String::as_str).collect();
        assert_answer_keys(&response.answers, &keys)?;
        let mut value = IndexMap::new();
        for (key, question) in questions {
            let message = format!("Jev returned an invalid or missing wave choice: {key}");
            let answer = choice_answer(&response.answers, key, &question.criteria, &message)?;
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let labels: Vec<&str> = question.criteria.keys().map(String::as_str).collect();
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
            let score = probabilities.get(&choice).copied().unwrap_or_default();
            let alternatives = top_alternatives(&probabilities, &str::to_owned);
            value.insert(
                key.clone(),
                WaveChoice {
                    choice,
                    confidence,
                    score,
                    probabilities,
                    alternatives,
                },
            );
        }
        let result = WaveDecision {
            value,
            model: response.model,
            usage: response.usage,
            questions: keys.len(),
        };
        self.notify(DecisionResult::Wave(result.clone())).await?;
        Ok(result)
    }

    async fn ask(&self, state: &JsonObject, questions: JsonObject) -> Result<Response> {
        let input = Value::Object(state.clone());
        if non_finite(&input) {
            return Err(Error::failed(
                "Decision state must contain only JSON-compatible values.",
            ));
        }
        let questions = Value::Object(questions);
        let provider = Arc::clone(&self.provider);
        let resources = &self.resources;
        resources
            .execute(ResourceKind::Decisions, |signal| async move {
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

    async fn notify(&self, result: DecisionResult) -> Result<()> {
        let Some(observer) = &self.on_decision else {
            return Ok(());
        };
        let timeout = self.event_timeout_ms;
        let observed = observer(result);
        self.resources
            .race(async move {
                tokio::time::timeout(Duration::from_millis(timeout), observed)
                    .await
                    .unwrap_or_else(|_| {
                        Err(Error::failed(format!(
                            "Decision observer did not settle within {timeout}ms."
                        )))
                    })
            })
            .await
    }
}

fn provider_failure(error: &ApiError) -> Error {
    let detail = error.to_string();
    Error::Decision {
        evidence: Evidence::ProviderFailure {
            detail: detail.clone(),
            status: error.status(),
        },
        message: detail,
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
        return Err(invalid(metadata));
    };
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    let (Some(model), Some(Value::Object(_)), Some(Value::Object(usage))) =
        (model, response.get("answers"), response.get("usage"))
    else {
        return Err(invalid(metadata));
    };
    exact_keys(&response, &["model", "answers", "usage"], metadata)?;
    let usage_message = "Jev returned invalid usage metadata.";
    exact_keys(usage, &["input_tokens", "output_tokens"], usage_message)?;
    let tokens = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_u64)
            .filter(|value| *value <= crate::resources::UNBOUNDED)
    };
    let (Some(input_tokens), Some(output_tokens)) =
        (tokens("input_tokens"), tokens("output_tokens"))
    else {
        return Err(invalid(usage_message));
    };
    let Some(Value::Object(answers)) = response.remove("answers") else {
        return Err(invalid(metadata));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        ScriptedProvider, choice_answer as answer, criteria, noul_answer, response, score_answer,
    };
    use crate::{RunLimits, signal::AbortController};
    use serde_json::json;
    use std::sync::Mutex;

    fn session(provider: &Arc<ScriptedProvider>) -> DecisionSession {
        DecisionSession::new(
            Arc::clone(provider) as Arc<dyn DecisionProvider>,
            SessionOptions::default(),
        )
    }

    #[tokio::test]
    async fn choice_probability_and_score_return_typed_metadata() {
        let provider = ScriptedProvider::new(vec![
            response(json!({ "selection": answer("b", &[("a", 0.2), ("b", 0.8)]) })),
            response(json!({ "verdict": noul_answer(0.7) })),
            response(json!({ "rating": score_answer(&["low", "mid", "high"], &[0.1, 0.2, 0.7]) })),
        ]);
        let session = session(&provider);
        let state = JsonObject::new();
        let picked = session
            .choose(&state, "pick", &criteria(&[("a", "A"), ("b", "B")]))
            .await
            .unwrap();
        assert_eq!(picked.value, "b");
        assert!((picked.probability - 0.8).abs() < 1e-9);
        assert_eq!(picked.alternatives[0].label, "b");
        let verdict = session.probability(&state, "is it").await.unwrap();
        assert!((verdict.value - 0.7).abs() < 1e-9);
        let levels = vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()];
        let scored = session.score(&state, "rate", &levels).await.unwrap();
        assert!((scored.expected - 1.6).abs() < 1e-9);
        assert_eq!(scored.alternatives[0].label, "high");
        assert_eq!(session.resources().snapshot().used.decisions, 3);
        assert_eq!(session.resources().snapshot().usage.input_tokens, 3);
    }

    #[tokio::test]
    async fn choice_rejects_missing_extra_and_non_normalized_distributions() {
        let cases = [
            json!({ "selection": answer("a", &[("a", 1.0)]) }),
            json!({ "selection": answer("a", &[("a", 0.5), ("b", 0.2), ("c", 0.3)]) }),
            json!({ "selection": answer("a", &[("a", 0.5), ("b", 0.1)]) }),
            json!({ "selection": answer("z", &[("a", 0.5), ("b", 0.5)]) }),
            json!({ "selection": answer("a", &[("a", 0.5), ("b", 0.5)]), "extra": {} }),
        ];
        for case in cases {
            let provider = ScriptedProvider::new(vec![response(case)]);
            let error = session(&provider)
                .choose(
                    &JsonObject::new(),
                    "pick",
                    &criteria(&[("a", "A"), ("b", "B")]),
                )
                .await
                .unwrap_err();
            assert!(error.is_decision(), "{error}");
        }
        let drift = ScriptedProvider::new(vec![response(
            json!({ "selection": answer("a", &[("a", 0.33), ("b", 0.33), ("c", 0.33)]) }),
        )]);
        session(&drift)
            .choose(
                &JsonObject::new(),
                "pick",
                &criteria(&[("a", "A"), ("b", "B"), ("c", "C")]),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn envelopes_and_usage_reject_extra_keys() {
        let mut bad = response(json!({ "verdict": noul_answer(0.5) }));
        bad["usage"]["cached"] = json!(1);
        let provider = ScriptedProvider::new(vec![bad]);
        let error = session(&provider)
            .probability(&JsonObject::new(), "is it")
            .await
            .unwrap_err();
        assert_eq!(error.message(), "Jev returned invalid usage metadata.");
    }

    #[tokio::test]
    async fn forks_share_the_decision_budget() {
        let provider =
            ScriptedProvider::repeating(response(json!({ "verdict": noul_answer(0.5) })));
        let root = DecisionSession::new(
            Arc::clone(&provider) as Arc<dyn DecisionProvider>,
            SessionOptions {
                resources: RunResourceOptions {
                    limits: Some(RunLimits {
                        decisions: 10,
                        ..RunLimits::default()
                    }),
                    ..RunResourceOptions::default()
                },
                ..SessionOptions::default()
            },
        );
        let fork = root.fork(None);
        for index in 0..10 {
            let target = if index % 2 == 0 { &root } else { &fork };
            target.probability(&JsonObject::new(), "q").await.unwrap();
        }
        let error = fork.probability(&JsonObject::new(), "q").await.unwrap_err();
        assert!(error.is_limit());
        assert_eq!(provider.calls(), 10);
    }

    #[tokio::test]
    async fn provider_failure_and_cancellation_keep_distinct_evidence() {
        let provider = ScriptedProvider::failing(ApiError::Status {
            status: 422,
            message: "422 bad".to_owned(),
            request_id: None,
        });
        let error = session(&provider)
            .probability(&JsonObject::new(), "q")
            .await
            .unwrap_err();
        assert_eq!(
            error.evidence(),
            Some(&Evidence::ProviderFailure {
                detail: "422 bad".to_owned(),
                status: Some(422)
            })
        );
        assert_eq!(wave_failure_kind(&error), WaveFailure::Bisect);
        let controller = AbortController::new();
        let cancelled = DecisionSession::new(
            provider as Arc<dyn DecisionProvider>,
            SessionOptions {
                resources: RunResourceOptions {
                    signal: Some(controller.signal()),
                    ..RunResourceOptions::default()
                },
                ..SessionOptions::default()
            },
        );
        controller.abort("stop");
        let error = cancelled
            .probability(&JsonObject::new(), "q")
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
        assert_eq!(wave_failure_kind(&error), WaveFailure::Fatal);
    }

    #[tokio::test]
    async fn observers_see_each_decision_and_time_out() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider =
            ScriptedProvider::repeating(response(json!({ "verdict": noul_answer(0.5) })));
        let sink = Arc::clone(&seen);
        let observed = session(&provider).observe(Arc::new(move |result: DecisionResult| {
            if let Ok(mut seen) = sink.lock() {
                seen.push(result.kind());
            }
            Box::pin(async { Ok(()) })
        }));
        observed.probability(&JsonObject::new(), "q").await.unwrap();
        assert_eq!(
            seen.lock().map(|seen| seen.clone()).unwrap_or_default(),
            vec!["probability"]
        );
        let slow = DecisionSession::new(
            provider as Arc<dyn DecisionProvider>,
            SessionOptions {
                event_timeout_ms: Some(5),
                ..SessionOptions::default()
            },
        )
        .observe(Arc::new(|_| Box::pin(std::future::pending())));
        let error = slow.probability(&JsonObject::new(), "q").await.unwrap_err();
        assert_eq!(
            error.message(),
            "Decision observer did not settle within 5ms."
        );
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

    #[tokio::test]
    async fn waves_validate_every_question() {
        let mut questions = IndexMap::new();
        questions.insert(
            "q1".to_owned(),
            WaveQuestion {
                instruction: "one".into(),
                criteria: criteria(&[("x", "X"), ("y", "Y")]),
            },
        );
        questions.insert(
            "q2".to_owned(),
            WaveQuestion {
                instruction: "two".into(),
                criteria: criteria(&[("m", "M"), ("n", "N")]),
            },
        );
        let provider = ScriptedProvider::new(vec![response(json!({
            "q1": answer("y", &[("x", 0.3), ("y", 0.7)]),
            "q2": answer("m", &[("m", 0.6), ("n", 0.4)]),
        }))]);
        let wave = session(&provider)
            .choose_wave(&JsonObject::new(), &questions)
            .await
            .unwrap();
        assert_eq!(wave.value["q1"].choice, "y");
        assert_eq!(wave.value["q2"].alternatives.len(), 2);
        assert_eq!(wave.questions, 2);
    }
}
