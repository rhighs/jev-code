use std::fmt;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};

use crate::client::{
    ApiError, DecisionProvider, http_client, post_json_with_retry, sensitive_header,
    validate_timeout_ms,
};
use crate::providers::{
    ParsedQuestion, argmax_distribution, build_response, clamp_unit, count_float, expected_score,
    normalize_distribution, parse_questions, rounded_score_index, state_to_input, usage_tokens,
    zero_based_legend,
};
use crate::signal::Signal;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_MODEL: &str = "gemini-decision-1";

#[derive(Clone, Debug, Default)]
pub struct GeminiDecisionsConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub struct GeminiDecisionsClient {
    api_key_header: HeaderValue,
    base_url: String,
    model: String,
    timeout_ms: u64,
    http: reqwest::Client,
}

impl fmt::Debug for GeminiDecisionsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiDecisionsClient")
            .field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl GeminiDecisionsClient {
    pub fn new(config: GeminiDecisionsConfig) -> Result<Self, ApiError> {
        let api_key = config
            .api_key
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Config(
                    "No Gemini API key was provided. Set GEMINI_API_KEY (or GOOGLE_API_KEY) or configure the gemini provider."
                        .to_owned(),
                )
            })?;
        let api_key_header = sensitive_header(
            &api_key,
            "Gemini API key contains invalid HTTP header characters.",
        )?;
        let base_url = config
            .base_url
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let model = config
            .model
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let timeout_ms = validate_timeout_ms(config.timeout_ms)?;
        Ok(Self {
            api_key_header,
            base_url,
            model,
            timeout_ms,
            http: http_client()?,
        })
    }

    pub async fn decisions(
        &self,
        state: &Value,
        questions: &Value,
        signal: &Signal,
    ) -> Result<Value, ApiError> {
        let parsed = parse_questions(questions)?;
        let mut translated_questions = Map::new();
        for (name, question) in &parsed {
            translated_questions.insert((*name).to_owned(), translate_question(question));
        }
        let body = json!({
            "model": self.model,
            "input": state_to_input(state),
            "questions": translated_questions,
        });
        let url = format!("{}/v1beta/decisions", self.base_url);
        let payload = body.to_string();
        let response =
            post_json_with_retry(&self.http, &url, &payload, self.timeout_ms, signal, |_| {
                let mut headers = HeaderMap::new();
                headers.insert(
                    HeaderName::from_static("x-goog-api-key"),
                    self.api_key_header.clone(),
                );
                headers
            })
            .await?;
        translate_response(&response, &parsed, &self.model)
    }
}

impl DecisionProvider for GeminiDecisionsClient {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(self.decisions(state, questions, signal))
    }
}

fn translate_question(question: &ParsedQuestion<'_>) -> Value {
    match question {
        ParsedQuestion::Noul { instructions } => json!({
            "type": "noul",
            "instructions": instructions,
        }),
        ParsedQuestion::Choice {
            instructions,
            criteria,
        } => json!({
            "type": "choice",
            "instructions": instructions,
            "criteria": criteria,
        }),
        ParsedQuestion::Score {
            instructions,
            levels,
        } => {
            let legend: Map<String, Value> = levels
                .iter()
                .enumerate()
                .map(|(index, label)| ((index + 1).to_string(), json!(label)))
                .collect();
            json!({
                "type": "score",
                "instructions": instructions,
                "legend": legend,
            })
        }
    }
}

fn remap_one_based_legend(raw: Option<&Value>, levels: &[&str]) -> Map<String, Value> {
    let mut legend = zero_based_legend(levels);
    if let Some(entries) = raw.and_then(Value::as_object) {
        for (key, value) in entries {
            if let Ok(one_based) = key.trim().parse::<usize>()
                && (1..=levels.len()).contains(&one_based)
                && let Some(label) = value.as_str()
            {
                legend.insert((one_based - 1).to_string(), json!(label));
            }
        }
    }
    legend
}

fn remap_one_based_probabilities(raw: Option<&Value>, count: usize) -> IndexMap<String, f64> {
    let mut map = IndexMap::new();
    if let Some(entries) = raw.and_then(Value::as_object) {
        for (key, value) in entries {
            if let Ok(one_based) = key.trim().parse::<usize>()
                && (1..=count).contains(&one_based)
                && let Some(prob) = value.as_f64()
            {
                map.insert((one_based - 1).to_string(), prob);
            }
        }
    }
    map
}

fn translate_response(
    response: &Value,
    questions: &[(&str, ParsedQuestion<'_>)],
    default_model: &str,
) -> Result<Value, ApiError> {
    let Some(root) = response.as_object() else {
        return Err(ApiError::Status {
            status: 502,
            message: "Gemini Decisions response was not a JSON object.".to_owned(),
        });
    };
    let Some(raw_answers) = root.get("answers").and_then(Value::as_object) else {
        return Err(ApiError::Status {
            status: 502,
            message: "Gemini Decisions response is missing an `answers` object.".to_owned(),
        });
    };
    let mut answers = Map::new();
    for (name, question) in questions {
        let Some(raw) = raw_answers.get(*name).and_then(Value::as_object) else {
            return Err(ApiError::Status {
                status: 502,
                message: format!("Gemini Decisions response missing answer for \"{name}\"."),
            });
        };
        let normalized = match question {
            ParsedQuestion::Noul { .. } => {
                let value = raw
                    .get("noul")
                    .or_else(|| raw.get("probability"))
                    .and_then(Value::as_f64)
                    .map(clamp_unit)
                    .ok_or_else(|| ApiError::Status {
                        status: 502,
                        message: format!(
                            "Gemini Decisions noul answer for \"{name}\" missing numeric value."
                        ),
                    })?;
                json!({ "type": "noul", "noul": value })
            }
            ParsedQuestion::Choice { criteria, .. } => {
                let keys: Vec<String> = criteria.keys().cloned().collect();
                let explicit = raw
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|choice| criteria.contains_key(*choice));
                let mut raw_probs = IndexMap::new();
                if let Some(entries) = raw.get("probabilities").and_then(Value::as_object) {
                    for (key, value) in entries {
                        if let Some(prob) = value.as_f64() {
                            raw_probs.insert(key.clone(), prob);
                        }
                    }
                }
                let probabilities = normalize_distribution(&keys, &raw_probs, explicit);
                let chosen = explicit
                    .map(str::to_owned)
                    .or_else(|| argmax_distribution(&probabilities).map(|(key, _)| key))
                    .ok_or_else(|| ApiError::Status {
                        status: 502,
                        message: format!(
                            "Gemini Decisions choice answer for \"{name}\" had no valid choice."
                        ),
                    })?;
                let confidence = raw
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .map(clamp_unit)
                    .or_else(|| probabilities.get(&chosen).and_then(Value::as_f64))
                    .unwrap_or(1.0);
                json!({
                    "type": "choice",
                    "choice": chosen,
                    "confidence": confidence,
                    "probabilities": probabilities,
                })
            }
            ParsedQuestion::Score { levels, .. } => {
                let keys: Vec<String> = (0..levels.len()).map(|idx| idx.to_string()).collect();
                let max = count_float(levels.len() - 1);
                let shifted_score = raw
                    .get("score")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite())
                    .map(|value| (value - 1.0).clamp(0.0, max));
                let fallback = shifted_score
                    .and_then(|value| rounded_score_index(value, levels.len()))
                    .map(|idx| idx.to_string());
                let raw_probs =
                    remap_one_based_probabilities(raw.get("probabilities"), levels.len());
                let probabilities = normalize_distribution(&keys, &raw_probs, fallback.as_deref());
                let score =
                    shifted_score.unwrap_or_else(|| expected_score(&probabilities, levels.len()));
                let confidence = raw
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .map(clamp_unit)
                    .or_else(|| argmax_distribution(&probabilities).map(|(_, prob)| prob))
                    .unwrap_or(1.0);
                let legend = remap_one_based_legend(raw.get("legend"), levels);
                json!({
                    "type": "score",
                    "score": score,
                    "confidence": confidence,
                    "legend": legend,
                    "probabilities": probabilities,
                })
            }
        };
        answers.insert((*name).to_owned(), normalized);
    }
    let model = root
        .get("model")
        .or_else(|| root.get("modelVersion"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_model)
        .to_owned();
    let (input_tokens, output_tokens) = if root.get("usageMetadata").is_some() {
        usage_tokens(
            root.get("usageMetadata"),
            &["promptTokenCount", "inputTokens", "input_tokens"],
            &["candidatesTokenCount", "outputTokens", "output_tokens"],
        )
    } else {
        usage_tokens(
            root.get("usage"),
            &["input_tokens", "promptTokenCount"],
            &["output_tokens", "candidatesTokenCount"],
        )
    };
    Ok(build_response(model, answers, input_tokens, output_tokens))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indexmap::IndexMap;
    use serde_json::json;

    use super::{GeminiDecisionsClient, GeminiDecisionsConfig};
    use crate::client::{
        ApiError, DecisionProvider, choice_question, noul_question, score_question,
    };
    use crate::decisions::{Decisions, State};
    use crate::providers::test_support::{reply, serve};
    use crate::run_context::RunContext;
    use crate::signal::Signal;

    fn client(base_url: String) -> GeminiDecisionsClient {
        GeminiDecisionsClient::new(GeminiDecisionsConfig {
            api_key: Some("gemini-secret-key".to_owned()),
            base_url: Some(base_url),
            model: None,
            timeout_ms: Some(2_000),
        })
        .expect("create GeminiDecisionsClient")
    }

    #[tokio::test]
    async fn maps_one_based_score_legend_and_usage_metadata() {
        let body = json!({
            "model": "gemini-decision-1",
            "answers": {
                "pick": {
                    "type": "choice",
                    "choice": "beta",
                    "confidence": 0.75,
                    "probabilities": { "alpha": 0.25, "beta": 0.75 }
                },
                "truth": {
                    "type": "noul",
                    "noul": 0.64
                },
                "rating": {
                    "type": "score",
                    "score": 3.0,
                    "confidence": 0.8,
                    "legend": { "1": "poor", "2": "fair", "3": "good", "4": "excellent" },
                    "probabilities": { "1": 0.05, "2": 0.1, "3": 0.8, "4": 0.05 }
                }
            },
            "usageMetadata": {
                "promptTokenCount": 120,
                "candidatesTokenCount": 9
            }
        })
        .to_string();
        let (url, handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &body,
        )])
        .await;
        let mut criteria = IndexMap::new();
        criteria.insert("alpha".to_owned(), "First".to_owned());
        criteria.insert("beta".to_owned(), "Second".to_owned());
        let levels = vec![
            "poor".to_owned(),
            "fair".to_owned(),
            "good".to_owned(),
            "excellent".to_owned(),
        ];
        let questions = json!({
            "pick": choice_question("Pick", &criteria),
            "truth": noul_question("True?"),
            "rating": score_question("Rate", &levels),
        });
        let response = client(url)
            .decide(&json!({ "text": "sample" }), &questions, &Signal::never())
            .await
            .expect("gemini response");
        let requests = handle.await.expect("join loopback server");
        assert_eq!(requests.len(), 1);
        assert!(requests[0].head.starts_with("POST /v1beta/decisions "));
        assert!(
            requests[0]
                .head
                .contains("x-goog-api-key: gemini-secret-key")
        );
        assert_eq!(requests[0].body["model"], "gemini-decision-1");
        assert_eq!(
            requests[0].body["questions"]["rating"]["legend"],
            json!({ "1": "poor", "2": "fair", "3": "good", "4": "excellent" })
        );
        assert_eq!(
            response["usage"],
            json!({ "input_tokens": 120, "output_tokens": 9 })
        );
        assert_eq!(response["answers"]["pick"]["choice"], "beta");
        assert_eq!(
            response["answers"]["truth"],
            json!({ "type": "noul", "noul": 0.64 })
        );
        assert_eq!(response["answers"]["rating"]["score"], 2.0);
        assert_eq!(
            response["answers"]["rating"]["legend"],
            json!({ "0": "poor", "1": "fair", "2": "good", "3": "excellent" })
        );
        assert_eq!(
            response["answers"]["rating"]["probabilities"],
            json!({ "0": 0.05, "1": 0.1, "2": 0.8, "3": 0.05 })
        );
    }

    #[tokio::test]
    async fn decisions_engine_accepts_gemini_score_remapping() {
        let score_body = json!({
            "model": "gemini-decision-1",
            "answers": {
                "rating": {
                    "type": "score",
                    "score": 4.0,
                    "confidence": 1.0,
                    "legend": { "1": "none", "2": "low", "3": "mid", "4": "high" },
                    "probabilities": { "1": 0.0, "2": 0.0, "3": 0.0, "4": 1.0 }
                }
            },
            "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 2 }
        })
        .to_string();
        let (url, _handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &score_body,
        )])
        .await;
        let provider: Arc<dyn DecisionProvider> = Arc::new(client(url));
        let decisions = Decisions::new(provider, 10, &Signal::never(), 1, RunContext::new(), None);
        let result = decisions
            .score(
                &State::new(),
                "Rate",
                &[
                    "none".to_owned(),
                    "low".to_owned(),
                    "mid".to_owned(),
                    "high".to_owned(),
                ],
                None,
            )
            .await
            .expect("gemini score via Decisions");
        assert!((result.expected - 3.0).abs() < 1e-9);
    }

    #[test]
    fn debug_redacts_api_key_and_rejects_missing_key() {
        assert!(matches!(
            GeminiDecisionsClient::new(GeminiDecisionsConfig::default()),
            Err(ApiError::Config(_))
        ));
        let formatted = format!("{:?}", client("http://127.0.0.1:1".to_owned()));
        assert!(formatted.contains("[redacted]"));
        assert!(!formatted.contains("gemini-secret-key"));
    }
}
