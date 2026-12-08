use std::fmt;
use std::time::{Duration, SystemTime};

use futures_util::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};

use crate::signal::Signal;

pub const VERSION: &str = "0.6.0";
pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
pub const DEFAULT_MODEL: &str = "jev-latest";
const MAX_RAW_BODY_IN_MESSAGE: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub enum ApiError {
    Config(String),
    Status {
        status: u16,
        message: String,
        request_id: Option<String>,
    },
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

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

#[derive(Clone, Debug)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub backoff_initial_ms: u64,
    pub backoff_max_ms: u64,
    pub backoff_jitter: f64,
    pub max_retry_after_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            backoff_initial_ms: 500,
            backoff_max_ms: 5_000,
            backoff_jitter: 0.25,
            max_retry_after_ms: 60_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClientConfig {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub timeout_ms: Option<u64>,
    pub retry: Option<RetryPolicy>,
}

pub struct TypeSafeClient {
    authorization: HeaderValue,
    base_url: String,
    default_model: String,
    timeout_ms: u64,
    retry: RetryPolicy,
    http: reqwest::Client,
}

impl fmt::Debug for TypeSafeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypeSafeClient")
            .field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("timeout_ms", &self.timeout_ms)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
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
        let api_key = config.api_key.or_else(|| env("TYPESAFE_API_KEY")).ok_or_else(|| {
            ApiError::Config(
                "No API key was provided. Pass `api_key` in `ClientConfig` or set the TYPESAFE_API_KEY environment variable."
                    .to_owned(),
            )
        })?;
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|_| {
                ApiError::Config("API key contains invalid HTTP header characters.".to_owned())
            })?;
        authorization.set_sensitive(true);
        let base_url = config
            .base_url
            .or_else(|| env("TYPESAFE_BASE_URL"))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let default_model = config
            .default_model
            .or_else(|| env("TYPESAFE_DEFAULT_MODEL"))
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
            retry: config.retry.unwrap_or_default(),
            http: http_client()?,
        })
    }

    #[must_use]
    pub fn default_model(&self) -> &str {
        &self.default_model
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn system_one(
        &self,
        state: &Value,
        questions: &Value,
        signal: &Signal,
    ) -> Result<Value, ApiError> {
        validate_questions(questions)?;
        let body = json!({ "state": state, "questions": questions, "model": self.default_model });
        self.request(reqwest::Method::POST, "/v1/systemone", Some(&body), signal)
            .await
    }

    pub async fn models(&self, signal: &Signal) -> Result<Vec<Value>, ApiError> {
        let wire = self
            .request(reqwest::Method::GET, "/v1/models", None, signal)
            .await?;
        match wire.get("models") {
            Some(Value::Array(models)) => Ok(models.clone()),
            _ => Err(ApiError::Config(
                "Unexpected response shape from GET /v1/models; expected { models: [...] }."
                    .to_owned(),
            )),
        }
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        signal: &Signal,
    ) -> Result<Value, ApiError> {
        let url = format!("{}{path}", self.base_url);
        let payload = body.map(Value::to_string);
        let mut attempt: u32 = 0;
        loop {
            let retries_left = self.retry.max_retries.saturating_sub(attempt);
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, self.authorization.clone());
            insert(&mut headers, "accept", "application/json");
            insert(
                &mut headers,
                "user-agent",
                &format!("typesafe-sdk/{VERSION}"),
            );
            insert(
                &mut headers,
                "x-typesafe-sdk",
                &format!("typesafe-sdk/{VERSION}"),
            );
            insert(&mut headers, "x-typesafe-runtime", &runtime());
            if payload.is_some() {
                insert(&mut headers, "content-type", "application/json");
            }
            if attempt > 0 {
                insert(&mut headers, "x-typesafe-retry-count", &attempt.to_string());
            }
            let mut builder = self.http.request(method.clone(), &url).headers(headers);
            if let Some(payload) = &payload {
                builder = builder.body(payload.clone());
            }
            match self.attempt(builder, signal).await {
                Err(error @ (ApiError::Connection(_) | ApiError::Timeout(_)))
                    if retries_left > 0 =>
                {
                    backoff(self.retry_delay(attempt, None), signal).await?;
                }
                Err(error) => return Err(error),
                Ok((status, response_headers, text)) => {
                    if (200..300).contains(&status) {
                        return Ok(parse_body(&text));
                    }
                    if retries_left > 0 && retryable_status(status) {
                        backoff(self.retry_delay(attempt, Some(&response_headers)), signal).await?;
                    } else {
                        let parsed = parse_body(&text);
                        return Err(ApiError::Status {
                            status,
                            message: describe(status, &parsed, text.is_empty()),
                            request_id: response_headers
                                .get("x-typesafe-request-id")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned),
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

    fn retry_delay(&self, attempt: u32, headers: Option<&HeaderMap>) -> u64 {
        if let Some(after) = headers.and_then(retry_after_ms)
            && after <= self.retry.max_retry_after_ms
        {
            return after;
        }
        let exponential = self
            .retry
            .backoff_initial_ms
            .saturating_mul(1u64.checked_shl(attempt).unwrap_or(u64::MAX))
            .min(self.retry.backoff_max_ms);
        let jitter = 1.0 - random_unit() * self.retry.backoff_jitter;
        float_to_ms(to_float(exponential) * jitter)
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

async fn backoff(ms: u64, signal: &Signal) -> Result<(), ApiError> {
    tokio::select! {
        () = signal.cancelled() => Err(ApiError::Aborted),
        () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
    }
}

fn to_float(value: u64) -> f64 {
    u32::try_from(value).map_or(f64::from(u32::MAX), f64::from)
}

fn float_to_ms(value: f64) -> u64 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    let rounded = value.round();
    if !rounded.is_finite() || rounded >= 18_446_744_073_709_551_616.0 {
        return u64::MAX;
    }
    rounded as u64
}

fn random_unit() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return 0.5;
    }
    f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX)
}

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    if let Some(ms) = text("retry-after-ms").and_then(|raw| raw.parse::<f64>().ok())
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(float_to_ms(ms));
    }
    let raw = text("retry-after")?;
    if let Ok(seconds) = raw.parse::<f64>() {
        return (seconds.is_finite() && seconds >= 0.0).then(|| float_to_ms(seconds * 1000.0));
    }
    let date = httpdate::parse_http_date(raw).ok()?;
    let wait = date.duration_since(SystemTime::now()).unwrap_or_default();
    Some(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX))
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

pub fn validate_questions(questions: &Value) -> Result<(), ApiError> {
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
pub fn choice(instructions: &str, criteria: &Map<String, Value>) -> Value {
    json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
}

#[must_use]
pub fn noul(instructions: &str) -> Value {
    json!({ "type": "noul", "instructions": instructions })
}

#[must_use]
pub fn score(instructions: &str, levels: &[String]) -> Value {
    json!({ "type": "score", "instructions": instructions, "criteria": levels })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
            retry: Some(RetryPolicy {
                backoff_initial_ms: 1,
                backoff_max_ms: 1,
                ..RetryPolicy::default()
            }),
        })
        .expect("create test client")
    }

    #[tokio::test]
    async fn posts_systemone_with_auth_and_model_then_retries_server_errors() {
        let ok = reply("200 OK", "content-type: application/json\r\n", "{}");
        let busy = reply("503 Service Unavailable", "retry-after-ms: 1\r\n", "");
        let (url, handle) = serve(vec![busy, ok]).await;
        let questions = json!({ "q": noul("Is it?") });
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
            "content-type: application/json\r\nx-typesafe-request-id: r1\r\n",
            r#"{"detail":[{"loc":["body","state"],"msg":"too large"}]}"#,
        );
        let (url, handle) = serve(vec![bad]).await;
        let questions = json!({ "q": noul("Is it?") });
        let result = client(url)
            .system_one(&json!({}), &questions, &Signal::never())
            .await;
        assert_eq!(
            result,
            Err(ApiError::Status {
                status: 422,
                message: "422 state: too large".to_owned(),
                request_id: Some("r1".to_owned())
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

    #[test]
    fn score_questions_need_two_levels() {
        let questions = json!({ "rating": score("Rate", &["only".to_owned()]) });
        assert!(validate_questions(&questions).is_err());
        assert!(validate_questions(&json!({})).is_err());
    }

    #[test]
    fn retry_after_accepts_seconds_and_milliseconds() {
        let mut headers = HeaderMap::new();
        insert(&mut headers, "retry-after", "2");
        assert_eq!(retry_after_ms(&headers), Some(2000));
        insert(&mut headers, "retry-after-ms", "15");
        assert_eq!(retry_after_ms(&headers), Some(15));
    }
}
