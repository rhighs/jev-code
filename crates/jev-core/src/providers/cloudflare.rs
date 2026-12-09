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

pub const DEFAULT_BASE_URL: &str = "https://api.cloudflare.com";
pub const DEFAULT_MODEL: &str = "@cf/cloudflare/clef";

#[derive(Clone, Debug, Default)]
pub struct CloudflareClefConfig {
    pub api_key: Option<String>,
    pub account_id: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub struct CloudflareClefClient {
    authorization: HeaderValue,
    account_id: String,
    base_url: String,
    model: String,
    timeout_ms: u64,
    http: reqwest::Client,
}

impl fmt::Debug for CloudflareClefClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudflareClefClient")
            .field("api_key", &"[redacted]")
            .field("account_id", &self.account_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl CloudflareClefClient {
    pub fn new(config: CloudflareClefConfig) -> Result<Self, ApiError> {
        let api_key = config
            .api_key
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Config(
                    "No Cloudflare API token was provided. Set CLOUDFLARE_API_TOKEN or configure the cloudflare provider."
                        .to_owned(),
                )
            })?;
        let account_id = config
            .account_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ApiError::Config(
                    "No Cloudflare account ID was provided. Set CLOUDFLARE_ACCOUNT_ID or configure `accountId` for the cloudflare provider."
                        .to_owned(),
                )
            })?;
        if account_id
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '/' | '?' | '#'))
        {
            return Err(ApiError::Config(
                "Cloudflare account ID contains invalid path characters.".to_owned(),
            ));
        }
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
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned())
            .trim_start_matches('/')
            .to_owned();
        let timeout_ms = validate_timeout_ms(config.timeout_ms)?;
        Ok(Self {
            authorization,
            account_id,
            base_url,
            model,
            timeout_ms,
            http: http_client()?,
        })
    }

    pub async fn run(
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
            "state": state,
            "questions": translated_questions,
        });
        let url = format!(
            "{}/client/v4/accounts/{}/ai/run/{}",
            self.base_url, self.account_id, self.model
        );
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

impl DecisionProvider for CloudflareClefClient {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(self.run(state, questions, signal))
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
        } => {
            let options: Vec<&String> = criteria.keys().collect();
            json!({
                "type": "choice",
                "instructions": instructions,
                "options": options,
                "criteria": criteria,
            })
        }
        ParsedQuestion::Score {
            instructions,
            levels,
        } => json!({
            "type": "score",
            "instructions": instructions,
            "min": 0.0,
            "max": count_float(levels.len() - 1),
            "steps": levels.len(),
        }),
    }
}

fn cloudflare_error_message(root: &Map<String, Value>) -> String {
    for field in ["errors", "messages"] {
        if let Some(items) = root.get(field).and_then(Value::as_array) {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|item| {
                    item.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                })
                .filter(|text| !text.is_empty())
                .collect();
            if !parts.is_empty() {
                return parts.join("; ");
            }
        }
    }
    "Cloudflare Workers AI returned success=false.".to_owned()
}

fn extract_value_distribution(raw: Option<&Value>, count: usize) -> IndexMap<String, f64> {
    let mut map = IndexMap::new();
    match raw {
        Some(Value::Object(entries)) => {
            for (key, value) in entries {
                if let (Some(index), Some(prob)) = (parse_score_index(key, count), value.as_f64()) {
                    map.insert(index.to_string(), prob);
                }
            }
        }
        Some(Value::Array(items)) => {
            for (position, item) in items.iter().enumerate() {
                if let Some(prob) = item.as_f64() {
                    if position < count {
                        map.insert(position.to_string(), prob);
                    }
                    continue;
                }
                let index = item.get("value").and_then(|value| match value {
                    Value::String(text) => parse_score_index(text, count),
                    Value::Number(number) => parse_score_index(&number.to_string(), count),
                    _ => None,
                });
                if let (Some(index), Some(prob)) =
                    (index, item.get("probability").and_then(Value::as_f64))
                {
                    map.insert(index.to_string(), prob);
                }
            }
        }
        _ => {}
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
            message: "Cloudflare Clef response was not a JSON object.".to_owned(),
        });
    };
    if root.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(ApiError::Status {
            status: 502,
            message: cloudflare_error_message(root),
        });
    }
    let Some(result) = root.get("result").and_then(Value::as_object) else {
        return Err(ApiError::Status {
            status: 502,
            message: "Cloudflare Clef response is missing a `result` object.".to_owned(),
        });
    };
    let Some(raw_answers) = result.get("answers").and_then(Value::as_object) else {
        return Err(ApiError::Status {
            status: 502,
            message: "Cloudflare Clef result is missing an `answers` object.".to_owned(),
        });
    };
    let mut answers = Map::new();
    for (name, question) in questions {
        let Some(raw) = raw_answers.get(*name).and_then(Value::as_object) else {
            return Err(ApiError::Status {
                status: 502,
                message: format!("Cloudflare Clef response missing answer for \"{name}\"."),
            });
        };
        let normalized = match question {
            ParsedQuestion::Noul { .. } => {
                let value = raw
                    .get("probabilities")
                    .and_then(|probs| probs.get("true"))
                    .and_then(Value::as_f64)
                    .or_else(|| {
                        raw.get("noul")
                            .or_else(|| raw.get("probability"))
                            .and_then(Value::as_f64)
                    })
                    .or_else(|| {
                        raw.get("value")
                            .and_then(Value::as_bool)
                            .map(|flag| if flag { 0.99 } else { 0.01 })
                    })
                    .map(clamp_unit)
                    .ok_or_else(|| ApiError::Status {
                        status: 502,
                        message: format!(
                            "Cloudflare Clef noul answer for \"{name}\" missing `probabilities.true`."
                        ),
                    })?;
                json!({ "type": "noul", "noul": value })
            }
            ParsedQuestion::Choice { criteria, .. } => {
                let keys: Vec<String> = criteria.keys().cloned().collect();
                let mut raw_probs = IndexMap::new();
                if let Some(entries) = raw.get("probabilities").and_then(Value::as_object) {
                    for (key, value) in entries {
                        if let Some(prob) = value.as_f64() {
                            raw_probs.insert(key.clone(), prob);
                        }
                    }
                }
                let explicit = raw
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|choice| criteria.contains_key(*choice));
                let probabilities = normalize_distribution(&keys, &raw_probs, explicit);
                let chosen = if !raw_probs.is_empty() {
                    argmax_distribution(&probabilities).map(|(key, _)| key)
                } else {
                    explicit
                        .map(str::to_owned)
                        .or_else(|| argmax_distribution(&probabilities).map(|(key, _)| key))
                }
                .ok_or_else(|| ApiError::Status {
                    status: 502,
                    message: format!(
                        "Cloudflare Clef choice answer for \"{name}\" had no valid choice."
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
                let raw_score = raw
                    .get("score")
                    .or_else(|| raw.get("expected"))
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite());
                let fallback = raw_score
                    .and_then(|value| rounded_score_index(value, levels.len()))
                    .map(|idx| idx.to_string());
                let raw_probs = extract_value_distribution(
                    raw.get("value_distribution")
                        .or_else(|| raw.get("probabilities")),
                    levels.len(),
                );
                let has_distribution = !raw_probs.is_empty();
                let probabilities = normalize_distribution(&keys, &raw_probs, fallback.as_deref());
                let expected = expected_score(&probabilities, levels.len());
                let score = if has_distribution {
                    expected
                } else {
                    raw_score.map_or(expected, |value| value.clamp(0.0, max))
                };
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
    let model = result
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_model)
        .to_owned();
    let (input_tokens, output_tokens) = usage_tokens(
        result.get("usage"),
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

    use super::{CloudflareClefClient, CloudflareClefConfig};
    use crate::client::{
        ApiError, DecisionProvider, choice_question, noul_question, score_question,
    };
    use crate::decisions::{Decisions, State};
    use crate::providers::test_support::{reply, serve};
    use crate::run_context::RunContext;
    use crate::signal::Signal;

    fn client(base_url: String) -> CloudflareClefClient {
        CloudflareClefClient::new(CloudflareClefConfig {
            api_key: Some("cf-secret-token".to_owned()),
            account_id: Some("acct-42".to_owned()),
            base_url: Some(base_url),
            model: None,
            timeout_ms: Some(2_000),
        })
        .expect("create CloudflareClefClient")
    }

    #[tokio::test]
    async fn unwraps_clef_envelope_and_normalizes_all_question_types() {
        let ok_body = json!({
            "success": true,
            "result": {
                "answers": {
                    "pick": {
                        "probabilities": { "red": 0.2, "blue": 0.8 }
                    },
                    "flag": {
                        "probabilities": { "true": 0.77, "false": 0.23 }
                    },
                    "grade": {
                        "value_distribution": { "0": 0.1, "1": 0.3, "2": 0.6 }
                    }
                },
                "usage": { "prompt_tokens": 30, "completion_tokens": 4 }
            }
        })
        .to_string();
        let (url, handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &ok_body,
        )])
        .await;
        let mut criteria = IndexMap::new();
        criteria.insert("red".to_owned(), "Warm".to_owned());
        criteria.insert("blue".to_owned(), "Cool".to_owned());
        let levels = vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()];
        let questions = json!({
            "pick": choice_question("Color?", &criteria),
            "flag": noul_question("Flag?"),
            "grade": score_question("Grade?", &levels),
        });
        let result = client(url)
            .decide(&json!({ "k": "v" }), &questions, &Signal::never())
            .await
            .expect("clef response");
        let requests = handle.await.expect("join loopback server");
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .head
                .starts_with("POST /client/v4/accounts/acct-42/ai/run/@cf/cloudflare/clef ")
        );
        assert!(
            requests[0]
                .head
                .contains("authorization: Bearer cf-secret-token")
        );
        assert_eq!(requests[0].body["state"], json!({ "k": "v" }));
        assert_eq!(
            requests[0].body["questions"]["pick"]["options"],
            json!(["red", "blue"])
        );
        assert_eq!(requests[0].body["questions"]["grade"]["min"], 0.0);
        assert_eq!(requests[0].body["questions"]["grade"]["max"], 2.0);
        assert_eq!(requests[0].body["questions"]["grade"]["steps"], 3);
        assert_eq!(result["model"], "@cf/cloudflare/clef");
        assert_eq!(
            result["usage"],
            json!({ "input_tokens": 30, "output_tokens": 4 })
        );
        assert_eq!(result["answers"]["pick"]["choice"], "blue");
        assert_eq!(result["answers"]["pick"]["confidence"], 0.8);
        assert_eq!(
            result["answers"]["flag"],
            json!({ "type": "noul", "noul": 0.77 })
        );
        let score = result["answers"]["grade"]["score"]
            .as_f64()
            .expect("numeric expected score");
        assert!((score - 1.5).abs() < 1e-9);
        assert_eq!(
            result["answers"]["grade"]["legend"],
            json!({ "0": "low", "1": "mid", "2": "high" })
        );
    }

    #[tokio::test]
    async fn success_false_returns_status_error_and_decisions_engine_accepts_clef() {
        let err_body = json!({
            "success": false,
            "errors": [{ "code": 7003, "message": "Invalid route" }],
            "messages": [],
            "result": null
        })
        .to_string();
        let (url, _handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &err_body,
        )])
        .await;
        let error = client(url)
            .decide(
                &json!({}),
                &json!({ "q": noul_question("Ok?") }),
                &Signal::never(),
            )
            .await
            .expect_err("expected status error");
        assert!(matches!(error, ApiError::Status { .. }));
        assert!(error.to_string().contains("Invalid route"));

        let ok_body = json!({
            "success": true,
            "result": {
                "answers": {
                    "selection": { "probabilities": { "x": 0.25, "y": 0.75 } }
                },
                "usage": { "input_tokens": 11, "output_tokens": 1 }
            }
        })
        .to_string();
        let (url, _handle) = serve(vec![reply(
            "200 OK",
            "content-type: application/json\r\n",
            &ok_body,
        )])
        .await;
        let provider: Arc<dyn DecisionProvider> = Arc::new(client(url));
        let decisions = Decisions::new(provider, 5, &Signal::never(), 1, RunContext::new(), None);
        let mut criteria = IndexMap::new();
        criteria.insert("x".to_owned(), "X".to_owned());
        criteria.insert("y".to_owned(), "Y".to_owned());
        assert_eq!(
            decisions
                .choose(&State::new(), "Pick", &criteria)
                .await
                .expect("clef choose"),
            "y"
        );
    }

    #[test]
    fn requires_account_id_and_redacts_token_in_debug() {
        let no_account = CloudflareClefClient::new(CloudflareClefConfig {
            api_key: Some("cf-token".to_owned()),
            account_id: None,
            ..CloudflareClefConfig::default()
        });
        assert!(matches!(no_account, Err(ApiError::Config(_))));
        let bad_account = CloudflareClefClient::new(CloudflareClefConfig {
            api_key: Some("cf-token".to_owned()),
            account_id: Some("bad/acct".to_owned()),
            ..CloudflareClefConfig::default()
        });
        assert!(matches!(bad_account, Err(ApiError::Config(_))));
        let formatted = format!("{:?}", client("http://127.0.0.1:1".to_owned()));
        assert!(formatted.contains("[redacted]"));
        assert!(!formatted.contains("cf-secret-token"));
    }
}
