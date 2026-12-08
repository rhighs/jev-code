use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::run_context::{DecisionKind, DecisionPathEntry, PathChoice, RunContext};
use crate::types::{
    DecisionEventData, DecisionIdentity, DecisionOption, Error, JsonObject, Result, Usage,
};
use jev_sdk::{
    CellChoice, Criteria, DecisionAlternative, DecisionProvider, DecisionSession, ResourceKind,
    RunLimits, RunResourceOptions, RunResources, SessionOptions, Signal, WaveDecision, WaveFailure,
    WaveQuestion, is_near_tie, wave_failure_kind,
};

pub type State = JsonObject;
pub type RetryState = fn(&State) -> State;
pub type DecisionSink =
    Arc<dyn Fn(DecisionEventData) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type SkipHook = Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;

pub const MAX_WAVE_REQUEST_BYTES: usize = 24_000;
const EVENT_TIMEOUT_MS: u64 = 5_000;

#[derive(Clone, Debug, Default)]
pub struct WaveQuestionSpec {
    pub instruction: String,
    pub criteria: Criteria,
    pub slot: Option<String>,
    pub kind: Option<DecisionKind>,
    pub identity: DecisionIdentity,
    pub answer: Option<String>,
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

#[derive(Clone, Debug, PartialEq)]
pub struct WaveAnswer {
    pub choice: String,
    pub decision_id: Option<u64>,
    pub alternatives: Vec<DecisionAlternative>,
    pub near_tie: bool,
}

#[derive(Clone, Default)]
pub struct PathDecisionRequest {
    pub scope: String,
    pub question_key: String,
    pub kind: Option<DecisionKind>,
    pub context: Option<RunContext>,
    pub answer: Option<String>,
    pub answers: Option<IndexMap<String, String>>,
    pub identity: DecisionIdentity,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreResult {
    pub expected: f64,
    pub probabilities: Vec<f64>,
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

fn choice_question(instruction: &str, criteria: &Criteria) -> Value {
    json!({ "type": "choice", "instructions": instruction, "criteria": criteria })
}

#[must_use]
pub fn wave_request_bytes(state: &State, questions: &IndexMap<String, WaveQuestionSpec>) -> usize {
    let asked: JsonObject = questions
        .iter()
        .map(|(key, spec)| {
            (
                key.clone(),
                choice_question(&spec.instruction, &spec.criteria),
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

#[derive(Clone)]
pub struct Decisions {
    session: DecisionSession,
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
        initial: Option<RunLimits>,
    ) -> Self {
        let resources = RunResourceOptions {
            limits: Some(RunLimits {
                decisions: max_requests,
                ..RunLimits::default()
            }),
            signal: Some(signal.clone()),
            concurrency: Some(concurrency),
            initial,
            ..RunResourceOptions::default()
        };
        Self {
            session: DecisionSession::new(
                provider,
                SessionOptions {
                    resources,
                    ..SessionOptions::default()
                },
            ),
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
    pub fn public_session(&self, state: Arc<dyn Fn() -> State + Send + Sync>) -> DecisionSession {
        let decisions = self.clone();
        self.session.observe(Arc::new(move |result| {
            let decisions = decisions.clone();
            let state = Arc::clone(&state);
            Box::pin(async move {
                let mut event = DecisionEventData {
                    model: result.model().to_owned(),
                    ..DecisionEventData::default()
                };
                match result {
                    jev_sdk::DecisionResult::Choice(result) => {
                        event.identity = identity_of(&state());
                        event.choice = Some(result.value);
                        event.confidence = Some(result.confidence);
                        event.options = Some(options(&result.alternatives));
                    }
                    jev_sdk::DecisionResult::Probability(result) => {
                        event.identity = identity_of(&state());
                        event.probability = Some(result.value);
                    }
                    jev_sdk::DecisionResult::Score(result) => {
                        event.identity = identity_of(&state());
                        event.choice = Some(crate::types::num(result.expected.round()).to_string());
                        event.confidence = Some(result.confidence);
                        event.options = Some(options(&result.alternatives));
                    }
                    jev_sdk::DecisionResult::ManyChoice(result) => {
                        event.questions = Some(u64::try_from(result.questions).unwrap_or(u64::MAX));
                    }
                    jev_sdk::DecisionResult::Wave(result) => {
                        event.identity = identity_of(&state());
                        let wave = decisions.context.allocate_wave_id()?;
                        for (slot, answer) in result.value {
                            decisions
                                .emit(DecisionEventData {
                                    choice: Some(answer.choice),
                                    confidence: Some(answer.confidence),
                                    model: event.model.clone(),
                                    options: Some(options(&answer.alternatives)),
                                    identity: event.identity.merge(&DecisionIdentity::slot(slot)),
                                    wave: Some(wave),
                                    ..DecisionEventData::default()
                                })
                                .await?;
                        }
                        return Ok(());
                    }
                }
                decisions.emit(event).await
            })
        }))
    }

    #[must_use]
    pub fn fork(&self, signal: &Signal) -> Self {
        Self {
            session: self.session.fork(Some(signal)),
            ..self.clone()
        }
    }

    #[must_use]
    pub fn signal(&self) -> &Signal {
        self.session.signal()
    }

    #[must_use]
    pub fn resources(&self) -> &RunResources {
        self.session.resources()
    }

    #[must_use]
    pub fn run_context(&self) -> &RunContext {
        &self.context
    }

    #[must_use]
    pub fn requests(&self) -> u64 {
        self.resources().snapshot().used.decisions
    }

    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.requests() >= self.max_requests
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        let usage = self.resources().snapshot().usage;
        Usage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        }
    }

    pub fn throw_if_aborted(&self) -> Result<()> {
        self.resources().throw_if_aborted()
    }

    pub fn assert_request_budget(&self, count: u64) -> Result<()> {
        self.resources()
            .assert_available(ResourceKind::Decisions, count)
            .map_err(|error| {
                if error.is_limit() {
                    error.with_message(format!("Request budget exhausted ({}).", self.max_requests))
                } else {
                    error
                }
            })
    }

    async fn emit(&self, data: DecisionEventData) -> Result<()> {
        let Some(sink) = &self.on_decision else {
            return Ok(());
        };
        let pending = sink(data);
        self.resources()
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
            let result = self
                .session
                .choose(&candidate, instructions, criteria)
                .await?;
            self.emit(DecisionEventData {
                choice: Some(result.value.clone()),
                confidence: Some(result.confidence),
                model: result.model.clone(),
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
            let result = self.session.probability(&candidate, instructions).await?;
            self.emit(DecisionEventData {
                probability: Some(result.value),
                model: result.model.clone(),
                identity: identity_of(&candidate),
                ..DecisionEventData::default()
            })
            .await?;
            Ok(result.value)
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
            let result = self.session.score(&candidate, instructions, levels).await?;
            self.emit(DecisionEventData {
                choice: Some(crate::types::num(result.expected.round()).to_string()),
                confidence: Some(result.confidence),
                model: result.model.clone(),
                options: Some(options(&result.alternatives)),
                identity: identity_of(&candidate),
                ..DecisionEventData::default()
            })
            .await?;
            Ok(ScoreResult {
                expected: result.expected,
                probabilities: result.probabilities,
            })
        })
        .await
    }

    pub fn choose_many<'a>(
        &'a self,
        state: &'a State,
        instructions: IndexMap<String, String>,
        criteria: &'a Criteria,
    ) -> BoxFuture<'a, Result<IndexMap<String, CellChoice>>> {
        Box::pin(async move {
            match self
                .session
                .choose_many(state, &instructions, criteria)
                .await
            {
                Ok(result) => {
                    self.emit(DecisionEventData {
                        questions: Some(u64::try_from(result.questions).unwrap_or(u64::MAX)),
                        model: result.model.clone(),
                        ..DecisionEventData::default()
                    })
                    .await?;
                    Ok(result.value)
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
        let result = self.session.choose(state, instructions, criteria).await?;
        let alternatives = result.alternatives.clone();
        let near_tie = is_near_tie(&alternatives, &result.value);
        let decision_id = context.allocate_decision_id()?;
        let identity = identity_of(state).merge(&request.identity);
        let answer = request.answer.clone().or_else(|| {
            request
                .answers
                .as_ref()
                .and_then(|answers| answers.get(&result.value).cloned())
        });
        context.record_decision(
            &request.scope,
            DecisionPathEntry {
                decision_id,
                question_key: request.question_key.clone(),
                identity: identity.clone(),
                chosen: result.value.clone(),
                alternatives: alternatives.clone(),
                near_tie,
                kind: request.kind.unwrap_or(DecisionKind::Structural),
                answer,
                answers: request.answers.clone(),
            },
        )?;
        self.emit(DecisionEventData {
            choice: Some(result.value.clone()),
            confidence: Some(result.confidence),
            model: result.model.clone(),
            options: Some(options(&alternatives)),
            decision_id: Some(decision_id),
            near_tie: Some(near_tie),
            identity,
            ..DecisionEventData::default()
        })
        .await?;
        Ok(PathChoice {
            choice: result.value,
            decision_id,
            alternatives,
            near_tie,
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
                        alternatives: vec![DecisionAlternative {
                            label: first.clone(),
                            probability: 1.0,
                        }],
                        near_tie: false,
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
            let asked: IndexMap<String, WaveQuestion> = part
                .iter()
                .map(|(key, spec)| {
                    (
                        key.clone(),
                        WaveQuestion {
                            instruction: spec.instruction.clone(),
                            criteria: spec.criteria.clone(),
                        },
                    )
                })
                .collect();
            let result = match self.attempt_wave(state, &asked, request).await {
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
                let answer = spec.answer.clone().or_else(|| {
                    spec.answers
                        .as_ref()
                        .and_then(|answers| answers.get(&cell.choice).cloned())
                });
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
                        alternatives: cell.alternatives.clone(),
                        near_tie,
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
        questions: &IndexMap<String, WaveQuestion>,
        request: &WaveRequest,
    ) -> Result<WaveDecision> {
        match self.session.choose_wave(state, questions).await {
            Err(error) if error.is_max_tokens() => match request.retry_state {
                Some(build) => {
                    self.throw_if_aborted()?;
                    self.session.choose_wave(&build(state), questions).await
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
                    answer: spec.answer.clone(),
                    answers: spec.answers.clone(),
                    identity: spec.identity.merge(&DecisionIdentity::slot(slot)),
                },
            )
            .await?;
        Ok(WaveAnswer {
            choice: choice.choice,
            decision_id: Some(choice.decision_id),
            alternatives: choice.alternatives,
            near_tie: choice.near_tie,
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
        let entry =
            json_bytes(&json!({ key.clone(): choice_question(&spec.instruction, &spec.criteria) }))
                - 2;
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
    use super::*;
    use jev_sdk::testing::{ScriptedProvider, choice_answer, criteria, response};
    use std::sync::Mutex;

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
                return Err(jev_sdk::ApiError::Status {
                    status: 422,
                    message: "422 too many".into(),
                    request_id: None,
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

    #[test]
    fn wave_worst_case_adds_the_bisection_depth() {
        assert_eq!(wave_worst_case(1), 1);
        assert_eq!(wave_worst_case(4), 6);
        assert_eq!(wave_worst_case(5), 8);
    }

    #[tokio::test]
    async fn public_session_preserves_scalar_events_and_shared_accounting() {
        let provider = ScriptedProvider::new(vec![
            response(json!({"verdict": jev_sdk::testing::noul_answer(0.7)})),
            response(
                json!({"rating": jev_sdk::testing::score_answer(&["low", "high"], &[0.2, 0.8])}),
            ),
        ]);
        let (decisions, events) = decisions(provider);
        let state: State = serde_json::from_value(
            json!({"generation": {"field": "command", "phase": "bash_ast", "slot": "program"}}),
        )
        .unwrap();
        let observed = state.clone();
        let session = decisions.public_session(Arc::new(move || observed.clone()));
        session.probability(&state, "likely").await.unwrap();
        session
            .score(&state, "rate", &["low".into(), "high".into()])
            .await
            .unwrap();
        assert_eq!(decisions.requests(), 2);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].probability, Some(0.7));
        assert_eq!(events[0].identity.slot.as_deref(), Some("program"));
        assert_eq!(events[1].choice.as_deref(), Some("1"));
        assert!(events[1].options.is_some());
    }

    #[tokio::test]
    async fn public_session_many_choice_emits_questions_without_reading_identity() {
        let answer = choice_answer("a", &[("a", 1.0), ("b", 0.0)]);
        let provider = ScriptedProvider::new(vec![response(
            json!({"first": answer.clone(), "second": answer}),
        )]);
        let (decisions, events) = decisions(provider);
        let session =
            decisions.public_session(Arc::new(|| panic!("many-choice must not read identity")));
        let instructions = IndexMap::from([
            ("first".into(), "choose first".into()),
            ("second".into(), "choose second".into()),
        ]);
        session
            .choose_many(
                &State::new(),
                &instructions,
                &criteria(&[("a", "A"), ("b", "B")]),
            )
            .await
            .unwrap();
        assert_eq!(decisions.requests(), 1);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].questions, Some(2));
        assert_eq!(events[0].model, "jev-test");
        assert_eq!(events[0].identity, DecisionIdentity::default());
    }

    #[tokio::test]
    async fn public_session_wave_emits_one_event_per_slot_with_one_wave_id() {
        let answer = choice_answer("a", &[("a", 1.0), ("b", 0.0)]);
        let provider = ScriptedProvider::new(vec![response(
            json!({"first": answer.clone(), "second": answer}),
        )]);
        let (decisions, events) = decisions(provider);
        let state: State = serde_json::from_value(
            json!({"generation": {"field": "command", "phase": "bash_ast", "slot": "program"}}),
        )
        .unwrap();
        let observed = state.clone();
        let session = decisions.public_session(Arc::new(move || observed.clone()));
        let criteria = criteria(&[("a", "A"), ("b", "B")]);
        let questions = ["first", "second"]
            .into_iter()
            .map(|slot| {
                (
                    slot.into(),
                    WaveQuestion {
                        instruction: format!("choose {slot}"),
                        criteria: criteria.clone(),
                    },
                )
            })
            .collect();
        session.choose_wave(&state, &questions).await.unwrap();
        assert_eq!(decisions.requests(), 1);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].wave, events[1].wave);
        assert!(events[0].wave.is_some());
        assert_eq!(events[0].identity.slot.as_deref(), Some("first"));
        assert_eq!(events[1].identity.slot.as_deref(), Some("second"));
        assert!(
            events
                .iter()
                .all(|event| event.choice.as_deref() == Some("a")
                    && event.confidence == Some(0.9)
                    && event.options.is_some()
                    && event.identity.field.as_deref() == Some("command"))
        );
    }
}
