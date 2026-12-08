use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::client::{ApiError, DecisionProvider};
use crate::decisions::Criteria;
use crate::signal::Signal;

pub type Responder = Box<dyn Fn(&Value, &Value) -> Result<Value, ApiError> + Send + Sync>;

pub struct ScriptedProvider {
    queue: Mutex<VecDeque<Result<Value, ApiError>>>,
    fallback: Option<Responder>,
    calls: AtomicUsize,
    requests: Mutex<Vec<(Value, Value)>>,
}

impl fmt::Debug for ScriptedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptedProvider")
            .field("calls", &self.calls.load(Ordering::SeqCst))
            .field("has_fallback", &self.fallback.is_some())
            .finish_non_exhaustive()
    }
}

impl ScriptedProvider {
    #[must_use]
    pub fn new(responses: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(responses.into_iter().map(Ok).collect()),
            fallback: None,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        })
    }

    #[must_use]
    pub fn repeating(response: Value) -> Arc<Self> {
        Self::responder(Box::new(move |_, _| Ok(response.clone())))
    }

    #[must_use]
    pub fn failing(error: ApiError) -> Arc<Self> {
        Self::responder(Box::new(move |_, _| Err(error.clone())))
    }

    #[must_use]
    pub fn responder(responder: Responder) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            fallback: Some(responder),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        })
    }

    #[must_use]
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn requests(&self) -> Vec<(Value, Value)> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DecisionProvider for ScriptedProvider {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        _signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((state.clone(), questions.clone()));
            let queued = self
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            match (queued, &self.fallback) {
                (Some(result), _) => result,
                (None, Some(responder)) => responder(state, questions),
                (None, None) => Err(ApiError::Connection(
                    "ScriptedProvider has no more responses.".to_owned(),
                )),
            }
        })
    }
}

#[must_use]
pub fn response(answers: Value) -> Value {
    json!({ "model": "jev-test", "answers": answers, "usage": { "input_tokens": 1, "output_tokens": 1 } })
}

#[must_use]
pub fn choice_answer(choice: &str, probabilities: &[(&str, f64)]) -> Value {
    let distribution: Map<String, Value> = probabilities
        .iter()
        .map(|(label, probability)| ((*label).to_owned(), json!(probability)))
        .collect();
    json!({ "type": "choice", "choice": choice, "confidence": 0.9, "probabilities": distribution })
}

#[must_use]
pub fn noul_answer(value: f64) -> Value {
    json!({ "type": "noul", "noul": value })
}

#[must_use]
pub fn score_answer(levels: &[&str], probabilities: &[f64]) -> Value {
    let legend: Map<String, Value> = levels
        .iter()
        .enumerate()
        .map(|(index, level)| (index.to_string(), json!(level)))
        .collect();
    let distribution: Map<String, Value> = probabilities
        .iter()
        .enumerate()
        .map(|(index, probability)| (index.to_string(), json!(probability)))
        .collect();
    let best = probabilities
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(index, _)| index);
    json!({ "type": "score", "score": best, "confidence": 0.9, "legend": legend, "probabilities": distribution })
}

#[must_use]
pub fn criteria(entries: &[(&str, &str)]) -> Criteria {
    entries
        .iter()
        .map(|(key, text)| ((*key).to_owned(), (*text).to_owned()))
        .collect()
}
