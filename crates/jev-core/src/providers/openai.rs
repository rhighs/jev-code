use std::fmt;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};

use crate::client::{
    ApiError, DecisionProvider, bearer_header, http_client, post_json_with_retry,
    validate_timeout_ms,
};
use crate::providers::{
    ParsedQuestion, argmax_distribution, build_response, clamp_unit, count_float, expected_score,
    normalize_distribution, parse_questions, parse_score_index, rounded_score_index,
    state_to_input, usage_tokens, zero_based_legend,
};
use crate::signal::Signal;

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

#[derive(Clone, Debug, Default)]
pub struct OpenAiDecisionsConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub struct OpenAiDecisionsClient {
    authorization: HeaderValue,
    base_url: String,
    model: String,
    timeout_ms: u64,
    http: reqwest::Client,
}

impl fmt::Debug for OpenAiDecisionsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiDecisionsClient")
            .field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl OpenAiDecisionsClient {
    pub fn new(config: OpenAiDecisionsConfig) -> Result<Self, ApiError> {
        let api_key = config
            .api_key
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Config(
                    "No OpenAI API key was provided. Set OPENAI_API_KEY or configure the openai provider."
                        .to_owned(),
                )
            })?;
        let authorization = bearer_header(&api_key)?;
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
            authorization,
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
        let translated_questions: Vec<Value> = parsed
            .iter()
            .map(|(name, question)| translate_question(name, question))
            .collect();
        let body = json!({
            "model": self.model,
            "input": state_to_input(state),
            "questions": translated_questions,
        });
        let url = format!("{}/v1/decisions", self.base_url);
        let payload = body.to_string();
        let response =
            post_json_with_retry(&self.http, &url, &payload, self.timeout_ms, signal, |_| {
                let mut headers = HeaderMap::new();
                headers.insert(AUTHORIZATION, self.authorization.clone());
                headers
            })
            .await?;
        translate_response(&response, &parsed, &self.model)
    }
}

impl DecisionProvider for OpenAiDecisionsClient {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(self.decisions(state, questions, signal))
    }
}

fn translate_question(name: &str, question: &ParsedQuestion<'_>) -> Value {
    match question {
        ParsedQuestion::Choice {
            instructions,
            criteria,
        } => {
            let choices: Vec<Value> = criteria
                .iter()
                .map(|(key, value)| {
                    let description = value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned);
                    json!({ "value": key, "description": description })
                })
                .collect();
            json!({
                "name": name,
                "type": "choice",
                "instructions": instructions,
                "choices": choices,
            })
        }
        ParsedQuestion::Noul { instructions } => json!({
            "name": name,
            "type": "predicate",
            "instructions": instructions,
        }),
        ParsedQuestion::Score {
            instructions,
            levels,
        } => {
            let translated_levels: Vec<Value> = levels
                .iter()
                .enumerate()
                .map(|(index, label)| json!({ "value": index, "label": label }))
                .collect();
            json!({
                "name": name,
                "type": "score",
                "instructions": instructions,
                "levels": translated_levels,
            })
        }
    }
}

fn refusal_reason(object: &Map<String, Value>) -> Option<String> {
    if object.get("type").and_then(Value::as_str) == Some("refusal") {
        let reason = object
            .get("reason")
            .or_else(|| object.get("message"))
            .or_else(|| object.get("refusal"))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("Model refused decision question.");
        return Some(reason.to_owned());
    }
    object
        .get("refusal")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

fn extract_choice_probabilities(raw: Option<&Value>) -> IndexMap<String, f64> {
    let mut map = IndexMap::new();
    match raw {
        Some(Value::Array(items)) => {
            for item in items {
                let Some(key) = item.get("value").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(prob) = item.get("probability").and_then(Value::as_f64) {
                    map.insert(key.to_owned(), prob);
                }
            }
        }
        Some(Value::Object(entries)) => {
            for (key, value) in entries {
                if let Some(prob) = value.as_f64() {
                    map.insert(key.clone(), prob);
                }
            }
        }
        _ => {}
    }
    map
}

fn extract_score_probabilities(raw: Option<&Value>, count: usize) -> IndexMap<String, f64> {
    let mut map = IndexMap::new();
    match raw {
        Some(Value::Array(items)) => {
            for item in items {
                let index = item.get("value").and_then(|value| match value {
                    Value::String(text) => parse_score_index(text, count),
                    Value::Number(number) => number
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .filter(|value| *value < count)
                        .or_else(|| parse_score_index(&number.to_string(), count)),
                    _ => None,
                });
                if let (Some(index), Some(prob)) =
                    (index, item.get("probability").and_then(Value::as_f64))
                {
                    map.insert(index.to_string(), prob);
                }
            }
        }
        Some(Value::Object(entries)) => {
            for (key, value) in entries {
                if let (Some(index), Some(prob)) = (parse_score_index(key, count), value.as_f64()) {
                    map.insert(index.to_string(), prob);
                }
            }
        }
        _ => {}
    }
    map
}

fn extract_predicate_probability(answer: &Map<String, Value>) -> Option<f64> {
    if let Some(prob) = answer
        .get("probability")
        .or_else(|| answer.get("noul"))
        .and_then(Value::as_f64)
    {
        return Some(clamp_unit(prob));
    }
    if let Some(items) = answer.get("probabilities").and_then(Value::as_array) {
        for item in items {
            let is_true = matches!(item.get("value"), Some(Value::Bool(true)))
                || item
                    .get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.eq_ignore_ascii_case("true"));
            if is_true && let Some(prob) = item.get("probability").and_then(Value::as_f64) {
                return Some(clamp_unit(prob));
            }
        }
    }
    answer
        .get("value")
        .and_then(Value::as_bool)
        .map(|value| if value { 0.99 } else { 0.01 })
}

fn translate_response(
    response: &Value,
    questions: &[(&str, ParsedQuestion<'_>)],
    default_model: &str,
) -> Result<Value, ApiError> {
    let Some(root) = response.as_object() else {
        return Err(ApiError::Status {
            status: 502,
            message: "OpenAI Decisions response was not a JSON object.".to_owned(),
        });
    };
    if let Some(reason) = refusal_reason(root) {
        return Err(ApiError::Status {
            status: 422,
            message: format!("422 {reason}"),
        });
    }
    let Some(items) = root.get("answers").and_then(Value::as_array) else {
        return Err(ApiError::Status {
            status: 502,
            message: "OpenAI Decisions response is missing an `answers` array.".to_owned(),
        });
    };
    let mut by_name: IndexMap<&str, &Map<String, Value>> = IndexMap::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        if let Some(reason) = refusal_reason(object) {
            return Err(ApiError::Status {
                status: 422,
                message: format!("422 {reason}"),
            });
        }
        if let Some(name) = object.get("name").and_then(Value::as_str) {
            by_name.insert(name, object);
        }
    }
    let mut answers = Map::new();
    for (name, question) in questions {
        let Some(raw) = by_name.get(*name).copied() else {
            return Err(ApiError::Status {
                status: 502,
                message: format!("OpenAI Decisions response missing answer for \"{name}\"."),
            });
        };
        let normalized = match question {
            ParsedQuestion::Choice { criteria, .. } => {
                let keys: Vec<String> = criteria.keys().cloned().collect();
                let explicit = raw
                    .get("choice")
                    .or_else(|| raw.get("value"))
                    .and_then(Value::as_str)
                    .filter(|choice| criteria.contains_key(*choice));
                let raw_probs = extract_choice_probabilities(raw.get("probabilities"));
                let probabilities = normalize_distribution(&keys, &raw_probs, explicit);
                let chosen = explicit
                    .map(str::to_owned)
                    .or_else(|| argmax_distribution(&probabilities).map(|(key, _)| key))
                    .ok_or_else(|| ApiError::Status {
                        status: 502,
                        message: format!(
                            "OpenAI Decisions choice answer for \"{name}\" had no valid choice."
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
            ParsedQuestion::Noul { .. } => {
                let value = extract_predicate_probability(raw).ok_or_else(|| ApiError::Status {
                    status: 502,
                    message: format!(
                        "OpenAI Decisions predicate answer for \"{name}\" missing probability or boolean value."
                    ),
                })?;
                json!({ "type": "noul", "noul": value })
            }
            ParsedQuestion::Score { levels, .. } => {
                let keys: Vec<String> = (0..levels.len()).map(|idx| idx.to_string()).collect();
                let max = count_float(levels.len() - 1);
                let raw_score = raw
                    .get("score")
                    .or_else(|| raw.get("value"))
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite());
                let fallback = raw_score
                    .and_then(|value| rounded_score_index(value, levels.len()))
                    .map(|idx| idx.to_string());
                let raw_probs = extract_score_probabilities(raw.get("probabilities"), levels.len());
                let probabilities = normalize_distribution(&keys, &raw_probs, fallback.as_deref());
                let score = raw_score
                    .map(|value| value.clamp(0.0, max))
                    .unwrap_or_else(|| expected_score(&probabilities, levels.len()));
                let confidence = raw
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .map(clamp_unit)
                    .or_else(|| argmax_distribution(&probabilities).map(|(_, prob)| prob))
                    .unwrap_or(1.0);
                json!({
                    "type": "score",
                    "score": score,
                    "confidence": confidence,
                    "legend": zero_based_legend(levels),
                    "probabilities": probabilities,
                })
            }
        };
        answers.insert((*name).to_owned(), normalized);
    }
    let model = root
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_model)
        .to_owned();
    let (input_tokens, output_tokens) = usage_tokens(
        root.get("usage"),
        &["input_tokens", "prompt_tokens"],
        &["output_tokens", "completion_tokens"],
    );
    Ok(build_response(model, answers, input_tokens, output_tokens))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indexmap::IndexMap;
    use serde_json::json;

    use super::{OpenAiDecisionsClient, OpenAiDecisionsConfig};
    use crate::client::{
        ApiError, DecisionProvider, choice_question, noul_question, score_question,
    };
    use crate::decisions::{Decisions, State};
    use crate::providers::test_support::{reply, serve};
    use crate::run_context::RunContext;
    use crate::signal::Signal;

    fn client(base_url: String) -> OpenAiDecisionsClient {
        OpenAiDecisionsClient::new(OpenAiDecisionsConfig {
            api_key: Some("sk-openai-secret".to_owned()),
            base_url: Some(base_url),
            model: None,
            timeout_ms: Some(2_000),
        })
        .expect("create OpenAiDecisionsClient")
    }

    #[tokio::test]
    async fn translates_choice_predicate_and_score_and_retries_503() {
        let busy = reply("503 Service Unavailable", "retry-after-ms: 1\r\n", "");
        let ok_body = json!({
            "model": "gpt-6-luna",
            "answers": [
                {
                    "name": "pick",
                    "type": "choice",
                    "choice": "b",
                    "confidence": 0.85,
                    "probabilities": [
                        { "value": "a", "probability": 0.15 },
                        { "value": "b", "probability": 0.85 }
                    ]
                },
                {
                    "name": "check",
                    "type": "predicate",
                    "value": true,
                    "probability": 0.92,
                    "confidence": 0.92
                },
                {
                    "name": "fallback_pred",
                    "type": "predicate",
                    "value": false
                },
                {
                    "name": "rate",
                    "type": "score",
                    "score": 1.7,
                    "confidence": 0.7,
                    "probabilities": [
                        { "value": 0, "probability": 0.1 },
                        { "value": 1, "probability": 0.2 },
                        { "value": 2, "probability": 0.7 }
                    ]
                }
            ],
            "usage": { "input_tokens": 42, "output_tokens": 7 }
        })
        .to_string();
        let ok = reply("200 OK", "content-type: application/json\r\n", &ok_body);
        let (url, handle) = serve(vec![busy, ok]).await;
        let mut criteria = IndexMap::new();
        criteria.insert("a".to_owned(), "option A".to_owned());
        criteria.insert("b".to_owned(), "option B".to_owned());
        let levels = vec!["bad".to_owned(), "ok".to_owned(), "great".to_owned()];
        let questions = json!({
            "pick": choice_question("Pick one", &criteria),
            "check": noul_question("Is valid?"),
            "fallback_pred": noul_question("Fallback check?"),
            "rate": score_question("Rate quality", &levels),
        });
        let result = client(url)
            .decide(&json!("hello world"), &questions, &Signal::never())
            .await
            .expect("openai decisions response");
        let requests = handle.await.expect("join loopback server");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].head.starts_with("POST /v1/decisions "));
        assert!(
            requests[0]
                .head
                .contains("authorization: Bearer sk-openai-secret")
        );
        assert_eq!(requests[0].body["model"], "gpt-6-luna");
        assert_eq!(requests[0].body["input"], "hello world");
        assert_eq!(requests[0].body["questions"][0]["type"], "choice");
        assert_eq!(
            requests[0].body["questions"][0]["choices"],
            json!([
                { "value": "a", "description": "option A" },
                { "value": "b", "description": "option B" }
            ])
        );
        assert_eq!(requests[0].body["questions"][1]["type"], "predicate");
        assert_eq!(
            requests[0].body["questions"][3]["levels"],
            json!([
                { "value": 0, "label": "bad" },
                { "value": 1, "label": "ok" },
                { "value": 2, "label": "great" }
            ])
        );
        assert_eq!(result["model"], "gpt-6-luna");
        assert_eq!(
            result["usage"],
            json!({ "input_tokens": 42, "output_tokens": 7 })
        );
        assert_eq!(result["answers"]["pick"]["choice"], "b");
        assert_eq!(
            result["answers"]["check"],
            json!({ "type": "noul", "noul": 0.92 })
        );
        assert_eq!(
            result["answers"]["fallback_pred"],
            json!({ "type": "noul", "noul": 0.01 })
        );
        assert_eq!(result["answers"]["rate"]["score"], 1.7);
        assert_eq!(
            result["answers"]["rate"]["legend"],
            json!({ "0": "bad", "1": "ok", "2": "great" })
        );
    }

    #[tokio::test]
    async fn refusal_maps_to_422_and_decisions_engine_accepts_all_types() {
        let refusal_body = json!({
            "model": "gpt-6-luna",
            "answers": [
                { "name": "q", "type": "refusal", "reason": "policy refusal" }
            ]
        })
        .to_string();
        let (url, _handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &refusal_body,
        )])
        .await;
        let err = client(url)
            .decide(
                &json!({}),
                &json!({ "q": noul_question("Check") }),
                &Signal::never(),
            )
            .await
            .expect_err("expected refusal error");
        assert_eq!(err.status(), Some(422));

        let choice_res = json!({
            "model": "gpt-6-luna",
            "answers": [{
                "name": "selection",
                "type": "choice",
                "choice": "yes",
                "confidence": 0.9,
                "probabilities": [
                    { "value": "yes", "probability": 0.9 },
                    { "value": "no", "probability": 0.1 }
                ]
            }],
            "usage": { "input_tokens": 10, "output_tokens": 2 }
        })
        .to_string();
        let pred_res = json!({
            "model": "gpt-6-luna",
            "answers": [{
                "name": "verdict",
                "type": "predicate",
                "probability": 0.8
            }],
            "usage": { "input_tokens": 10, "output_tokens": 1 }
        })
        .to_string();
        let score_res = json!({
            "model": "gpt-6-luna",
            "answers": [{
                "name": "rating",
                "type": "score",
                "score": 1.0,
                "confidence": 0.8,
                "probabilities": [
                    { "value": 0, "probability": 0.2 },
                    { "value": 1, "probability": 0.8 }
                ]
            }],
            "usage": { "input_tokens": 10, "output_tokens": 2 }
        })
        .to_string();
        let (url, _handle) = serve(vec![
            reply("200 OK", "content-type: application/json\r\n", &choice_res),
            reply("200 OK", "content-type: application/json\r\n", &pred_res),
            reply("200 OK", "content-type: application/json\r\n", &score_res),
        ])
        .await;
        let provider: Arc<dyn DecisionProvider> = Arc::new(client(url));
        let decisions = Decisions::new(provider, 10, &Signal::never(), 2, RunContext::new(), None);
        let mut criteria = IndexMap::new();
        criteria.insert("yes".to_owned(), "Yes".to_owned());
        criteria.insert("no".to_owned(), "No".to_owned());
        assert_eq!(
            decisions
                .choose(&State::new(), "Choose", &criteria)
                .await
                .expect("choose"),
            "yes"
        );
        let prob = decisions
            .probability(&State::new(), "True?", None)
            .await
            .expect("probability");
        assert!((prob - 0.8).abs() < 1e-9);
        let rated = decisions
            .score(
                &State::new(),
                "Rate",
                &["low".to_owned(), "high".to_owned()],
                None,
            )
            .await
            .expect("score");
        assert!((rated.expected - 0.8).abs() < 1e-9);
    }

    #[test]
    fn debug_redacts_api_key_and_missing_key_errors() {
        let missing = OpenAiDecisionsClient::new(OpenAiDecisionsConfig::default());
        assert!(matches!(missing, Err(ApiError::Config(_))));
        let valid = client("http://127.0.0.1:1".to_owned());
        let formatted = format!("{valid:?}");
        assert!(formatted.contains("[redacted]"));
        assert!(!formatted.contains("sk-openai-secret"));
    }

    #[tokio::test]
    async fn aborts_when_signal_cancelled_and_surfaces_http_errors() {
        let controller = crate::signal::AbortController::new();
        controller.abort("stop");
        let aborted = client("http://127.0.0.1:1".to_owned())
            .decide(
                &json!({}),
                &json!({ "q": noul_question("Check") }),
                &controller.signal(),
            )
            .await;
        assert_eq!(aborted, Err(ApiError::Aborted));

        let err_body = json!({ "error": { "message": "invalid api key" } }).to_string();
        let (url, handle) = serve(vec![reply(
            "401 Unauthorized",
            "content-type: application/json\r\n",
            &err_body,
        )])
        .await;
        let err = client(url)
            .decide(
                &json!({}),
                &json!({ "q": noul_question("Check") }),
                &Signal::never(),
            )
            .await
            .expect_err("expected 401");
        assert_eq!(
            err,
            ApiError::Status {
                status: 401,
                message: "401 invalid api key".to_owned(),
            }
        );
        assert_eq!(handle.await.expect("join loopback server").len(), 1);
    }
}
