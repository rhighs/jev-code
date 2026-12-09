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
    normalize_distribution, parse_questions, parse_score_index, rounded_score_index, usage_tokens,
    zero_based_legend,
};
use crate::signal::Signal;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8000";
pub const DEFAULT_MODEL: &str = "gpt-4o-mini";
const SYSTEM_PROMPT: &str = "You are a deterministic decision engine. Return a JSON object answering every question key strictly according to the schema: exact option string for choice questions, probability in [0, 1] for noul questions, and integer score index in [0, N-1] for score questions.";

#[derive(Clone, Debug, Default)]
pub struct OpenAiCompatConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub struct OpenAiCompatClient {
    authorization: Option<HeaderValue>,
    base_url: String,
    model: String,
    timeout_ms: u64,
    http: reqwest::Client,
}

impl fmt::Debug for OpenAiCompatClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_state = if self.authorization.is_some() {
            "[redacted]"
        } else {
            "none"
        };
        f.debug_struct("OpenAiCompatClient")
            .field("api_key", &key_state)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatClient {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, ApiError> {
        let authorization = match config.api_key.filter(|value| !value.trim().is_empty()) {
            Some(key) => Some(bearer_header(&key)?),
            None => None,
        };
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

    pub async fn chat_decisions(
        &self,
        state: &Value,
        questions: &Value,
        signal: &Signal,
    ) -> Result<Value, ApiError> {
        let parsed = parse_questions(questions)?;
        let schema = build_json_schema(&parsed);
        let user_content = json!({
            "state": state,
            "questions": questions,
        })
        .to_string();
        let body = json!({
            "model": self.model,
            "temperature": 0,
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                { "role": "user", "content": user_content }
            ],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "jev_decisions",
                    "strict": true,
                    "schema": schema
                }
            }
        });
        let url = if self.base_url.ends_with("/v1") {
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/chat/completions", self.base_url)
        };
        let payload = body.to_string();
        let response =
            post_json_with_retry(&self.http, &url, &payload, self.timeout_ms, signal, |_| {
                let mut headers = HeaderMap::new();
                if let Some(auth) = &self.authorization {
                    headers.insert(AUTHORIZATION, auth.clone());
                }
                headers
            })
            .await?;
        translate_response(&response, &parsed, &self.model)
    }
}

impl DecisionProvider for OpenAiCompatClient {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(self.chat_decisions(state, questions, signal))
    }
}

fn build_json_schema(questions: &[(&str, ParsedQuestion<'_>)]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::with_capacity(questions.len());
    for (name, question) in questions {
        required.push(json!(name));
        let property = match question {
            ParsedQuestion::Choice { criteria, .. } => {
                let choices: Vec<&String> = criteria.keys().collect();
                json!({
                    "type": "string",
                    "enum": choices,
                })
            }
            ParsedQuestion::Noul { .. } => json!({
                "type": "number",
                "minimum": 0.0,
                "maximum": 1.0,
            }),
            ParsedQuestion::Score { levels, .. } => json!({
                "type": "integer",
                "minimum": 0,
                "maximum": levels.len() - 1,
            }),
        };
        properties.insert((*name).to_owned(), property);
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    })
}

fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    let rest = rest.trim_start_matches(['\r', '\n']);
    rest.strip_suffix("```").map_or(trimmed, str::trim)
}

fn parse_content_object(content: &Value) -> Result<Map<String, Value>, ApiError> {
    match content {
        Value::Object(map) => Ok(map.clone()),
        Value::String(text) => {
            let cleaned = strip_code_fence(text);
            let parsed: Value =
                serde_json::from_str(cleaned).map_err(|error| ApiError::Status {
                    status: 502,
                    message: format!(
                        "OpenAI-compatible response message content was not valid JSON: {error}"
                    ),
                })?;
            match parsed {
                Value::Object(map) => Ok(map),
                _ => Err(ApiError::Status {
                    status: 502,
                    message: "OpenAI-compatible response message JSON was not an object."
                        .to_owned(),
                }),
            }
        }
        _ => Err(ApiError::Status {
            status: 502,
            message: "OpenAI-compatible response missing `choices[0].message.content`.".to_owned(),
        }),
    }
}

fn translate_response(
    response: &Value,
    questions: &[(&str, ParsedQuestion<'_>)],
    default_model: &str,
) -> Result<Value, ApiError> {
    let Some(root) = response.as_object() else {
        return Err(ApiError::Status {
            status: 502,
            message: "OpenAI-compatible response was not a JSON object.".to_owned(),
        });
    };
    let Some(message) = root
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(Value::as_object)
    else {
        return Err(ApiError::Status {
            status: 502,
            message: "OpenAI-compatible response is missing `choices[0].message`.".to_owned(),
        });
    };
    if let Some(refusal) = message
        .get("refusal")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        return Err(ApiError::Status {
            status: 422,
            message: format!("422 {refusal}"),
        });
    }
    let Some(content) = message.get("content") else {
        return Err(ApiError::Status {
            status: 502,
            message: "OpenAI-compatible response missing `choices[0].message.content`.".to_owned(),
        });
    };
    let parsed_content = parse_content_object(content)?;
    let wants_answers_key = questions.iter().any(|(name, _)| *name == "answers");
    let answer_source = if !wants_answers_key
        && parsed_content.len() == 1
        && let Some(nested) = parsed_content.get("answers").and_then(Value::as_object)
    {
        nested
    } else {
        &parsed_content
    };
    let mut answers = Map::new();
    for (name, question) in questions {
        let Some(raw) = answer_source.get(*name) else {
            return Err(ApiError::Status {
                status: 502,
                message: format!("OpenAI-compatible response missing answer for \"{name}\"."),
            });
        };
        let normalized = match question {
            ParsedQuestion::Choice { criteria, .. } => {
                let keys: Vec<String> = criteria.keys().cloned().collect();
                let mut raw_probs = IndexMap::new();
                let (chosen_str, explicit_confidence) = match raw {
                    Value::String(choice) => (Some(choice.as_str()), None),
                    Value::Object(obj) => {
                        if let Some(entries) = obj.get("probabilities").and_then(Value::as_object) {
                            for (key, value) in entries {
                                if let Some(prob) = value.as_f64() {
                                    raw_probs.insert(key.clone(), prob);
                                }
                            }
                        }
                        let choice = obj
                            .get("choice")
                            .or_else(|| obj.get("value"))
                            .and_then(Value::as_str);
                        let conf = obj
                            .get("confidence")
                            .and_then(Value::as_f64)
                            .map(clamp_unit);
                        (choice, conf)
                    }
                    _ => (None, None),
                };
                if let Some(choice) = chosen_str
                    && !criteria.contains_key(choice)
                {
                    return Err(ApiError::Status {
                        status: 422,
                        message: format!(
                            "422 OpenAI-compatible provider returned invalid choice \"{choice}\" for \"{name}\"."
                        ),
                    });
                }
                let probabilities = normalize_distribution(&keys, &raw_probs, chosen_str);
                let chosen = chosen_str
                    .map(str::to_owned)
                    .or_else(|| argmax_distribution(&probabilities).map(|(key, _)| key))
                    .ok_or_else(|| ApiError::Status {
                        status: 502,
                        message: format!(
                            "OpenAI-compatible choice answer for \"{name}\" had no valid choice."
                        ),
                    })?;
                let confidence = explicit_confidence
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
                let value = match raw {
                    Value::Bool(flag) => Some(if *flag { 0.99 } else { 0.01 }),
                    Value::Number(number) => number.as_f64().map(clamp_unit),
                    Value::Object(obj) => obj
                        .get("noul")
                        .or_else(|| obj.get("probability"))
                        .and_then(Value::as_f64)
                        .map(clamp_unit)
                        .or_else(|| {
                            obj.get("value")
                                .and_then(Value::as_bool)
                                .map(|flag| if flag { 0.99 } else { 0.01 })
                        }),
                    _ => None,
                }
                .ok_or_else(|| ApiError::Status {
                    status: 502,
                    message: format!(
                        "OpenAI-compatible noul answer for \"{name}\" was not a number or boolean."
                    ),
                })?;
                json!({ "type": "noul", "noul": value })
            }
            ParsedQuestion::Score { levels, .. } => {
                let keys: Vec<String> = (0..levels.len()).map(|idx| idx.to_string()).collect();
                let max = count_float(levels.len() - 1);
                let mut raw_probs = IndexMap::new();
                let (raw_score, explicit_confidence) = match raw {
                    Value::Number(number) => (number.as_f64().filter(|v| v.is_finite()), None),
                    Value::Object(obj) => {
                        if let Some(entries) = obj.get("probabilities").and_then(Value::as_object) {
                            for (key, value) in entries {
                                if let (Some(idx), Some(prob)) =
                                    (parse_score_index(key, levels.len()), value.as_f64())
                                {
                                    raw_probs.insert(idx.to_string(), prob);
                                }
                            }
                        }
                        let score = obj
                            .get("score")
                            .or_else(|| obj.get("value"))
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite());
                        let conf = obj
                            .get("confidence")
                            .and_then(Value::as_f64)
                            .map(clamp_unit);
                        (score, conf)
                    }
                    _ => (None, None),
                };
                let fallback = raw_score
                    .and_then(|value| rounded_score_index(value, levels.len()))
                    .map(|idx| idx.to_string());
                if raw_score.is_none() && raw_probs.is_empty() {
                    return Err(ApiError::Status {
                        status: 502,
                        message: format!(
                            "OpenAI-compatible score answer for \"{name}\" was not numeric."
                        ),
                    });
                }
                let probabilities = normalize_distribution(&keys, &raw_probs, fallback.as_deref());
                let score = raw_score
                    .map(|value| value.clamp(0.0, max))
                    .unwrap_or_else(|| expected_score(&probabilities, levels.len()));
                let confidence = explicit_confidence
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
        &["prompt_tokens", "input_tokens"],
        &["completion_tokens", "output_tokens"],
    );
    Ok(build_response(model, answers, input_tokens, output_tokens))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use indexmap::IndexMap;
    use serde_json::json;

    use super::{OpenAiCompatClient, OpenAiCompatConfig};
    use crate::client::{DecisionProvider, choice_question, noul_question, score_question};
    use crate::decisions::{Decisions, State};
    use crate::providers::test_support::{reply, serve};
    use crate::run_context::RunContext;
    use crate::signal::Signal;

    #[tokio::test]
    async fn allows_keyless_local_server_and_enforces_strict_json_schema() {
        let content = json!({
            "pick": "rust",
            "valid": true,
            "quality": 2
        })
        .to_string();
        let body = json!({
            "model": "local-qwen",
            "choices": [
                { "index": 0, "message": { "role": "assistant", "content": content } }
            ],
            "usage": { "prompt_tokens": 50, "completion_tokens": 12 }
        })
        .to_string();
        let (url, handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &body,
        )])
        .await;
        let client = OpenAiCompatClient::new(OpenAiCompatConfig {
            api_key: None,
            base_url: Some(url),
            model: Some("local-qwen".to_owned()),
            timeout_ms: Some(2_000),
        })
        .expect("create keyless OpenAiCompatClient");
        let mut criteria = IndexMap::new();
        criteria.insert("rust".to_owned(), "Rust".to_owned());
        criteria.insert("go".to_owned(), "Go".to_owned());
        let levels = vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()];
        let questions = json!({
            "pick": choice_question("Language?", &criteria),
            "valid": noul_question("Valid?"),
            "quality": score_question("Quality?", &levels),
        });
        let result = client
            .decide(
                &json!({ "code": "fn main() {}" }),
                &questions,
                &Signal::never(),
            )
            .await
            .expect("openai-compat response");
        let requests = handle.await.expect("join loopback server");
        assert_eq!(requests.len(), 1);
        assert!(requests[0].head.starts_with("POST /v1/chat/completions "));
        assert!(
            !requests[0]
                .head
                .to_ascii_lowercase()
                .contains("authorization:")
        );
        assert_eq!(requests[0].body["temperature"], 0);
        assert_eq!(requests[0].body["response_format"]["type"], "json_schema");
        assert_eq!(
            requests[0].body["response_format"]["json_schema"]["strict"],
            true
        );
        assert_eq!(
            requests[0].body["response_format"]["json_schema"]["schema"]["properties"]["pick"]["enum"],
            json!(["rust", "go"])
        );
        assert_eq!(
            requests[0].body["response_format"]["json_schema"]["schema"]["properties"]["quality"]["maximum"],
            2
        );
        assert_eq!(result["model"], "local-qwen");
        assert_eq!(
            result["usage"],
            json!({ "input_tokens": 50, "output_tokens": 12 })
        );
        assert_eq!(result["answers"]["pick"]["choice"], "rust");
        assert_eq!(
            result["answers"]["pick"]["probabilities"],
            json!({ "rust": 1.0, "go": 0.0 })
        );
        assert_eq!(
            result["answers"]["valid"],
            json!({ "type": "noul", "noul": 0.99 })
        );
        assert_eq!(result["answers"]["quality"]["score"], 2.0);
        assert_eq!(
            result["answers"]["quality"]["probabilities"],
            json!({ "0": 0.0, "1": 0.0, "2": 1.0 })
        );
    }

    #[tokio::test]
    async fn sends_optional_bearer_token_handles_v1_base_url_and_works_with_decisions() {
        let choice_reply = json!({
            "model": "gpt-4o-mini",
            "choices": [{ "message": { "content": r#"{"selection":"b"}"# } }],
            "usage": { "prompt_tokens": 15, "completion_tokens": 3 }
        })
        .to_string();
        let noul_reply = json!({
            "model": "gpt-4o-mini",
            "choices": [{ "message": { "content": "```json\n{\"verdict\": 0.72}\n```" } }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 2 }
        })
        .to_string();
        let score_reply = json!({
            "model": "gpt-4o-mini",
            "choices": [{ "message": { "content": r#"{"rating":1}"# } }],
            "usage": { "prompt_tokens": 14, "completion_tokens": 2 }
        })
        .to_string();
        let (url, handle) = serve(vec![
            reply(
                "200 OK",
                "content-type: application/json\r\n",
                &choice_reply,
            ),
            reply("200 OK", "content-type: application/json\r\n", &noul_reply),
            reply("200 OK", "content-type: application/json\r\n", &score_reply),
        ])
        .await;
        let client = OpenAiCompatClient::new(OpenAiCompatConfig {
            api_key: Some("or-secret".to_owned()),
            base_url: Some(format!("{url}/v1")),
            model: None,
            timeout_ms: Some(2_000),
        })
        .expect("create keyed OpenAiCompatClient");
        let formatted = format!("{client:?}");
        assert!(formatted.contains("[redacted]"));
        assert!(!formatted.contains("or-secret"));
        let provider: Arc<dyn DecisionProvider> = Arc::new(client);
        let decisions = Decisions::new(provider, 10, &Signal::never(), 1, RunContext::new(), None);
        let mut criteria = IndexMap::new();
        criteria.insert("a".to_owned(), "A".to_owned());
        criteria.insert("b".to_owned(), "B".to_owned());
        assert_eq!(
            decisions
                .choose(&State::new(), "Pick", &criteria)
                .await
                .expect("compat choose"),
            "b"
        );
        let prob = decisions
            .probability(&State::new(), "True?", None)
            .await
            .expect("compat probability");
        assert!((prob - 0.72).abs() < 1e-9);
        let score = decisions
            .score(
                &State::new(),
                "Rate",
                &["bad".to_owned(), "good".to_owned()],
                None,
            )
            .await
            .expect("compat score");
        assert!((score.expected - 1.0).abs() < 1e-9);
        let requests = handle.await.expect("join loopback server");
        assert_eq!(requests.len(), 3);
        assert!(requests[0].head.starts_with("POST /v1/chat/completions "));
        assert!(requests[0].head.contains("authorization: Bearer or-secret"));
    }

    #[tokio::test]
    async fn refusal_and_out_of_enum_choice_return_422() {
        let refusal = json!({
            "model": "gpt-4o-mini",
            "choices": [{ "message": { "content": null, "refusal": "cannot answer" } }]
        })
        .to_string();
        let bad_choice = json!({
            "model": "gpt-4o-mini",
            "choices": [{ "message": { "content": r#"{"pick":"unknown"}"# } }]
        })
        .to_string();
        let (url, _handle) = serve(vec![
            reply("200 OK", "content-type: application/json\r\n", &refusal),
            reply("200 OK", "content-type: application/json\r\n", &bad_choice),
        ])
        .await;
        let client = OpenAiCompatClient::new(OpenAiCompatConfig {
            api_key: None,
            base_url: Some(url),
            model: None,
            timeout_ms: Some(2_000),
        })
        .expect("create OpenAiCompatClient");
        let err1 = client
            .decide(
                &json!({}),
                &json!({ "q": noul_question("Ok?") }),
                &Signal::never(),
            )
            .await
            .expect_err("expected refusal 422");
        assert_eq!(err1.status(), Some(422));
        let mut criteria = IndexMap::new();
        criteria.insert("a".to_owned(), "A".to_owned());
        criteria.insert("b".to_owned(), "B".to_owned());
        let err2 = client
            .decide(
                &json!({}),
                &json!({ "pick": choice_question("Pick", &criteria) }),
                &Signal::never(),
            )
            .await
            .expect_err("expected invalid choice 422");
        assert_eq!(err2.status(), Some(422));
    }
}
