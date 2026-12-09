use std::fmt;
use std::time::Duration;

use futures_util::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::decisions::Criteria;
use crate::signal::Signal;

pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
const DEFAULT_MODEL: &str = "jev-latest";
const MAX_RAW_BODY_IN_MESSAGE: usize = 200;
const MAX_RETRIES: u32 = 2;
const BACKOFF_INITIAL_MS: u64 = 500;
const BACKOFF_MAX_MS: u64 = 5_000;
const MAX_RETRY_AFTER_MS: u64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    Config(String),
    Status { status: u16, message: String },
    Connection(String),
    Timeout(u64),
    Aborted,
}

impl ApiError {
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) | Self::Status { message, .. } | Self::Connection(message) => {
                f.write_str(message)
            }
            Self::Timeout(ms) => write!(f, "Request timed out after {ms}ms."),
            Self::Aborted => f.write_str("Request was aborted."),
        }
    }
}

impl std::error::Error for ApiError {}

pub trait DecisionProvider: Send + Sync {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>>;
}

#[derive(Clone, Debug, Default)]
pub struct ClientConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub struct TypeSafeClient {
    authorization: HeaderValue,
    base_url: String,
    default_model: String,
    timeout_ms: u64,
    http: reqwest::Client,
}

impl fmt::Debug for TypeSafeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypeSafeClient")
            .field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

fn http_client() -> Result<reqwest::Client, ApiError> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .build()
        .map_err(|error| ApiError::Config(error.to_string()))
}

impl TypeSafeClient {
    pub fn new(config: ClientConfig) -> Result<Self, ApiError> {
        let api_key = config
            .api_key
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Config(
                    "No API key was provided. Pass `api_key` in `ClientConfig`.".to_owned(),
                )
            })?;
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
                ApiError::Config("API key contains invalid HTTP header characters.".to_owned())
            })?;
        authorization.set_sensitive(true);
        let base_url = config
            .base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let default_model = config
            .default_model
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let timeout_ms = config.timeout_ms.unwrap_or(10_000);
        if timeout_ms == 0 {
            return Err(ApiError::Config(
                "`timeout_ms` must be a positive number of milliseconds, got 0.".to_owned(),
            ));
        }
        Ok(Self {
            authorization,
            base_url,
            default_model,
            timeout_ms,
            http: http_client()?,
        })
    }

    pub async fn system_one(
        &self,
        state: &Value,
        questions: &Value,
        signal: &Signal,
    ) -> Result<Value, ApiError> {
        validate_questions(questions)?;
        let body = json!({ "state": state, "questions": questions, "model": self.default_model });
        let url = format!("{}/v1/systemone", self.base_url);
        let payload = body.to_string();
        let mut attempt: u32 = 0;
        loop {
            let retries_left = MAX_RETRIES.saturating_sub(attempt);
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, self.authorization.clone());
            insert(&mut headers, "accept", "application/json");
            let agent = format!("jev-code/{}", env!("CARGO_PKG_VERSION"));
            insert(&mut headers, "user-agent", &agent);
            insert(&mut headers, "x-typesafe-sdk", &agent);
            insert(&mut headers, "x-typesafe-runtime", &runtime());
            insert(&mut headers, "content-type", "application/json");
            if attempt > 0 {
                insert(&mut headers, "x-typesafe-retry-count", &attempt.to_string());
            }
            let builder = self.http.post(&url).headers(headers).body(payload.clone());
            match self.attempt(builder, signal).await {
                Err(error @ (ApiError::Connection(_) | ApiError::Timeout(_)))
                    if retries_left > 0 =>
                {
                    backoff(retry_delay(attempt, None), signal).await?;
                }
                Err(error) => return Err(error),
                Ok((status, response_headers, text)) => {
                    if (200..300).contains(&status) {
                        return Ok(parse_body(&text));
                    }
                    if retries_left > 0 && retryable_status(status) {
                        backoff(retry_delay(attempt, Some(&response_headers)), signal).await?;
                    } else {
                        let parsed = parse_body(&text);
                        return Err(ApiError::Status {
                            status,
                            message: describe(status, &parsed, text.is_empty()),
                        });
                    }
                }
            }
            attempt += 1;
        }
    }

    async fn attempt(
        &self,
        builder: reqwest::RequestBuilder,
        signal: &Signal,
    ) -> Result<(u16, HeaderMap, String), ApiError> {
        if signal.aborted() {
            return Err(ApiError::Aborted);
        }
        let timeout = Duration::from_millis(self.timeout_ms);
        let work = async {
            let response = builder
                .send()
                .await
                .map_err(|error| ApiError::Connection(format!("Connection error: {error}")))?;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let text = response
                .text()
                .await
                .map_err(|error| ApiError::Connection(format!("Connection error: {error}")))?;
            Ok((status, headers, text))
        };
        tokio::select! {
            () = signal.cancelled() => Err(ApiError::Aborted),
            result = tokio::time::timeout(timeout, work) => result.unwrap_or(Err(ApiError::Timeout(self.timeout_ms))),
        }
    }
}

impl DecisionProvider for TypeSafeClient {
    fn decide<'a>(
        &'a self,
        state: &'a Value,
        questions: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, Result<Value, ApiError>> {
        Box::pin(self.system_one(state, questions, signal))
    }
}

fn insert(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), value);
    }
}

fn runtime() -> String {
    format!(
        "rust ({}; {})",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..600).contains(&status)
}

fn retry_delay(attempt: u32, headers: Option<&HeaderMap>) -> u64 {
    if let Some(after) = headers.and_then(retry_after_ms)
        && after <= MAX_RETRY_AFTER_MS
    {
        return after;
    }
    let exponential = BACKOFF_INITIAL_MS
        .saturating_mul(1u64.checked_shl(attempt).unwrap_or(u64::MAX))
        .min(BACKOFF_MAX_MS);
    let quarter = exponential / 4;
    let mut bytes = [0u8; 4];
    if quarter == 0 || getrandom::fill(&mut bytes).is_err() {
        return exponential.saturating_sub(quarter / 2);
    }
    let jitter = u64::from(u32::from_le_bytes(bytes)) % (quarter + 1);
    exponential.saturating_sub(jitter)
}

async fn backoff(ms: u64, signal: &Signal) -> Result<(), ApiError> {
    tokio::select! {
        () = signal.cancelled() => Err(ApiError::Aborted),
        () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
    }
}

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    if let Some(ms) = text("retry-after-ms").and_then(|raw| raw.parse::<u64>().ok()) {
        return Some(ms);
    }
    text("retry-after")
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1_000))
}

fn parse_body(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

fn extract_message(body: &Value) -> Option<String> {
    match body {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Object(map) => {
            if let Some(Value::String(error)) = map.get("error") {
                return Some(error.clone());
            }
            if let Some(Value::String(message)) =
                map.get("error").and_then(|error| error.get("message"))
            {
                return Some(message.clone());
            }
            if let Some(Value::String(message)) = map.get("message") {
                return Some(message.clone());
            }
            match map.get("detail") {
                Some(Value::String(detail)) => Some(detail.clone()),
                Some(Value::Object(detail)) => detail
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                Some(Value::Array(errors)) => describe_validation_errors(errors),
                _ => None,
            }
        }
        _ => None,
    }
}

fn describe_validation_errors(errors: &[Value]) -> Option<String> {
    let parts: Vec<String> = errors
        .iter()
        .filter_map(|error| {
            let message = error.get("msg")?.as_str()?;
            let location = error
                .get("loc")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.as_str() != Some("body"))
                        .map(|item| {
                            item.as_str()
                                .map_or_else(|| item.to_string(), str::to_owned)
                        })
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .unwrap_or_default();
            Some(if location.is_empty() {
                message.to_owned()
            } else {
                format!("{location}: {message}")
            })
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn describe(status: u16, body: &Value, empty: bool) -> String {
    if let Some(detail) = extract_message(body) {
        return format!("{status} {detail}");
    }
    if empty {
        return format!("{status} status code (no body)");
    }
    let raw = match body {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if raw.chars().count() > MAX_RAW_BODY_IN_MESSAGE {
        format!(
            "{status} {}…",
            raw.chars()
                .take(MAX_RAW_BODY_IN_MESSAGE)
                .collect::<String>()
        )
    } else {
        format!("{status} {raw}")
    }
}

pub(crate) fn validate_questions(questions: &Value) -> Result<(), ApiError> {
    let Some(map) = questions.as_object().filter(|map| !map.is_empty()) else {
        return Err(ApiError::Config(
            "At least one question is required.".to_owned(),
        ));
    };
    for (name, question) in map {
        if question.get("type").and_then(Value::as_str) != Some("score") {
            continue;
        }
        let Some(criteria) = question.get("criteria").and_then(Value::as_array) else {
            return Err(ApiError::Config(format!(
                "Score question \"{name}\" has criteria that are not a list; score criteria must be a list of descriptions indexed by score from zero."
            )));
        };
        if criteria.len() < 2 {
            return Err(ApiError::Config(format!(
                "Score question \"{name}\" has {} criteria; at least two scores are required.",
                criteria.len()
            )));
        }
    }
    Ok(())
}

#[must_use]
pub(crate) fn choice_question(instructions: &str, criteria: &Criteria) -> Value {
    json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
}

#[must_use]
pub(crate) fn noul_question(instructions: &str) -> Value {
    json!({ "type": "noul", "instructions": instructions })
}

#[must_use]
pub(crate) fn score_question(instructions: &str, levels: &[String]) -> Value {
    json!({ "type": "score", "instructions": instructions, "criteria": levels })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{ApiError, ClientConfig, TypeSafeClient, noul_question};
    use crate::signal::Signal;

    fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn serve(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test listener");
        let address = listener
            .local_addr()
            .expect("read local test listener address");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = vec![0u8; 65536];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                requests.push(String::from_utf8_lossy(&buffer[..read]).into_owned());
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
            requests
        });
        (format!("http://{address}"), handle)
    }

    fn client(base_url: String) -> TypeSafeClient {
        TypeSafeClient::new(ClientConfig {
            api_key: Some("sk-test-123456789".to_owned()),
            base_url: Some(base_url),
            default_model: Some("jev-test".to_owned()),
            timeout_ms: Some(2_000),
        })
        .expect("create test client")
    }

    #[tokio::test]
    async fn posts_systemone_with_auth_and_model_then_retries_server_errors() {
        let ok = reply("200 OK", "content-type: application/json\r\n", "{}");
        let busy = reply("503 Service Unavailable", "retry-after-ms: 1\r\n", "");
        let (url, handle) = serve(vec![busy, ok]).await;
        let questions = json!({ "q": noul_question("Is it?") });
        let result = client(url)
            .system_one(&json!({ "a": 1 }), &questions, &Signal::never())
            .await;
        assert_eq!(result, Ok(json!({})));
        let requests = handle.await.expect("join test server");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /v1/systemone"));
        assert!(requests[0].contains("authorization: Bearer sk-test-123456789"));
        assert!(requests[0].contains("\"model\":\"jev-test\""));
        assert!(requests[1].contains("x-typesafe-retry-count: 1"));
    }

    #[tokio::test]
    async fn client_errors_surface_the_server_detail_without_retrying() {
        let bad = reply(
            "422 Unprocessable Entity",
            "content-type: application/json\r\n",
            r#"{"detail":[{"loc":["body","state"],"msg":"too large"}]}"#,
        );
        let (url, handle) = serve(vec![bad]).await;
        let questions = json!({ "q": noul_question("Is it?") });
        let result = client(url)
            .system_one(&json!({}), &questions, &Signal::never())
            .await;
        assert_eq!(
            result,
            Err(ApiError::Status {
                status: 422,
                message: "422 state: too large".to_owned(),
            })
        );
        assert_eq!(handle.await.expect("join test server").len(), 1);
    }

    #[test]
    fn rejects_invalid_header_api_key_and_redacts_debug() {
        let invalid = TypeSafeClient::new(ClientConfig {
            api_key: Some("bad\r\nkey".to_owned()),
            ..ClientConfig::default()
        });
        assert!(matches!(invalid, Err(ApiError::Config(_))));
        let valid = client("http://127.0.0.1:1".to_owned());
        let formatted = format!("{valid:?}");
        assert!(formatted.contains("[redacted]"), "{formatted}");
        assert!(!formatted.contains("sk-test-123456789"), "{formatted}");
    }
}
