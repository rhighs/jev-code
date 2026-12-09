use std::sync::OnceLock;

use futures_util::future::join_all;

use crate::decisions::Decisions;
use crate::pattern::Pattern;
use crate::run_context::PythonNode;
use crate::signal::AbortController;
use crate::types::{Error, Result};

pub const RUBRIC: [&str; 4] = [
    "does not address the purpose",
    "partially addresses the purpose",
    "correct but includes unneeded behavior",
    "correct and minimal",
];

static WANTS_RETURN: Pattern = Pattern::new(
    r"(?i)\b(?:returns?|compute|calculate|get|read|sum|count|total|check|parse|build|make|create|convert)\b",
);

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub index: usize,
    pub body: Vec<PythonNode>,
    pub source: String,
    pub kept: bool,
    pub reason: Option<String>,
    pub expected: Option<f64>,
}

pub trait SearchHooks: Sync {
    fn width(&self) -> usize;
    fn generate(
        &self,
        fork: Decisions,
        candidate: usize,
    ) -> impl Future<Output = Result<Vec<PythonNode>>> + Send;
    fn render(&self, body: &[PythonNode]) -> impl Future<Output = Result<String>> + Send;
    fn check(&self, source: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    fn score(
        &self,
        decisions: &Decisions,
        source: &str,
        candidate: usize,
    ) -> impl Future<Output = Result<f64>> + Send;
    fn report(&self, candidate: &Candidate) -> impl Future<Output = Result<()>> + Send;
}

#[must_use]
pub fn wants_return(purpose: &str) -> bool {
    WANTS_RETURN.is_match(purpose)
}

pub async fn search_unit(
    unit: &str,
    decisions: &Decisions,
    hooks: &impl SearchHooks,
) -> Result<Vec<Candidate>> {
    let controller = AbortController::new();
    let first_error: OnceLock<Error> = OnceLock::new();
    let outcomes = join_all((0..hooks.width()).map(|index| {
        let fork = decisions.fork(&controller.signal());
        let (controller, first_error) = (&controller, &first_error);
        async move {
            let outcome = hooks.generate(fork, index).await;
            if let Err(error) = &outcome {
                let _ = first_error.set(error.clone());
                controller.abort(error.message());
            }
            outcome
        }
    }))
    .await;
    if let Some(error) = first_error.into_inner() {
        return Err(error);
    }
    let mut candidates = Vec::new();
    for (index, body) in outcomes.into_iter().enumerate() {
        let body = body?;
        let source = hooks.render(&body).await?;
        let reason = hooks.check(&source).await?;
        candidates.push(Candidate {
            index,
            body,
            source,
            kept: false,
            reason,
            expected: None,
        });
    }
    let scores = join_all(
        candidates
            .iter()
            .filter(|candidate| candidate.reason.is_none())
            .map(|candidate| async {
                (
                    candidate.index,
                    hooks
                        .score(decisions, &candidate.source, candidate.index)
                        .await,
                )
            }),
    )
    .await;
    let mut best: Option<(usize, f64)> = None;
    for (index, score) in scores {
        let score = score?;
        candidates[index].expected = Some(score);
        if best.is_none_or(|(_, top)| score > top) {
            best = Some((index, score));
        }
    }
    if let Some((index, _)) = best {
        candidates[index].kept = true;
    }
    for candidate in &candidates {
        hooks.report(candidate).await?;
    }
    if best.is_none() {
        let reasons: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate.reason.as_deref().unwrap_or_default())
            .collect();
        return Err(Error::failed(format!(
            "Unit {unit}: every search candidate was dropped ({}).",
            reasons.join(", ")
        )));
    }
    Ok(candidates)
}
