pub mod cloudflare;
pub mod gemini;
pub mod openai;
pub mod openai_compat;

use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::client::{self, ApiError, ClientConfig, DecisionProvider, TypeSafeClient};
use crate::config::{Config, ProviderCredentials};

pub use cloudflare::{CloudflareClefClient, CloudflareClefConfig};
pub use gemini::{GeminiDecisionsClient, GeminiDecisionsConfig};
pub use openai::{OpenAiDecisionsClient, OpenAiDecisionsConfig};
pub use openai_compat::{OpenAiCompatClient, OpenAiCompatConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[serde(rename = "typesafe")]
    TypeSafe,
    #[serde(rename = "openai")]
    OpenAi,
    Gemini,
    Cloudflare,
    #[serde(rename = "openai-compat")]
    OpenAiCompat,
}

impl ProviderKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypeSafe => "typesafe",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
            Self::Cloudflare => "cloudflare",
            Self::OpenAiCompat => "openai-compat",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "typesafe" | "type-safe" | "type_safe" | "jev" | "systemone" => Some(Self::TypeSafe),
            "openai" | "open-ai" | "open_ai" | "luna" | "gpt-luna" | "gpt-6-luna" => {
                Some(Self::OpenAi)
            }
            "gemini" | "google" | "gemini-decision" | "gemini-decision-1" => Some(Self::Gemini),
            "cloudflare" | "cf" | "clef" | "workers-ai" => Some(Self::Cloudflare),
            "openai-compat" | "openai_compat" | "open-ai-compat" | "compat" | "local" | "vllm"
            | "llama.cpp" | "llamacpp" | "openrouter" => Some(Self::OpenAiCompat),
            _ => None,
        }
    }

    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::TypeSafe,
            Self::OpenAi,
            Self::Gemini,
            Self::Cloudflare,
            Self::OpenAiCompat,
        ]
    }

    #[must_use]
    pub const fn default_model(self) -> &'static str {
        match self {
            Self::TypeSafe => client::DEFAULT_MODEL,
            Self::OpenAi => openai::DEFAULT_MODEL,
            Self::Gemini => gemini::DEFAULT_MODEL,
            Self::Cloudflare => cloudflare::DEFAULT_MODEL,
            Self::OpenAiCompat => openai_compat::DEFAULT_MODEL,
        }
    }

    #[must_use]
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::TypeSafe => client::DEFAULT_BASE_URL,
            Self::OpenAi => openai::DEFAULT_BASE_URL,
            Self::Gemini => gemini::DEFAULT_BASE_URL,
            Self::Cloudflare => cloudflare::DEFAULT_BASE_URL,
            Self::OpenAiCompat => openai_compat::DEFAULT_BASE_URL,
        }
    }

    #[must_use]
    pub const fn api_key_env(self) -> &'static str {
        match self {
            Self::TypeSafe => "TYPESAFE_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::Cloudflare => "CLOUDFLARE_API_TOKEN",
            Self::OpenAiCompat => "OPENAI_COMPAT_API_KEY",
        }
    }

    #[must_use]
    pub const fn model_env(self) -> &'static str {
        match self {
            Self::TypeSafe => "TYPESAFE_DEFAULT_MODEL",
            Self::OpenAi => "OPENAI_MODEL",
            Self::Gemini => "GEMINI_MODEL",
            Self::Cloudflare => "CLOUDFLARE_MODEL",
            Self::OpenAiCompat => "OPENAI_COMPAT_MODEL",
        }
    }

    #[must_use]
    pub const fn base_url_env(self) -> &'static str {
        match self {
            Self::TypeSafe => "TYPESAFE_BASE_URL",
            Self::OpenAi => "OPENAI_BASE_URL",
            Self::Gemini => "GEMINI_BASE_URL",
            Self::Cloudflare => "CLOUDFLARE_BASE_URL",
            Self::OpenAiCompat => "OPENAI_COMPAT_BASE_URL",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSummary {
    pub id: &'static str,
    pub default_model: &'static str,
    pub api_key_env: &'static str,
    pub configured: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSpec {
    pub kind: ProviderKind,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub account_id: Option<String>,
    pub timeout_ms: Option<u64>,
}

pub fn build_provider(spec: ProviderSpec) -> Result<Arc<dyn DecisionProvider>, ApiError> {
    match spec.kind {
        ProviderKind::TypeSafe => Ok(Arc::new(TypeSafeClient::new(ClientConfig {
            api_key: spec.api_key,
            base_url: spec.base_url,
            default_model: spec.model,
            timeout_ms: spec.timeout_ms,
        })?)),
        ProviderKind::OpenAi => Ok(Arc::new(OpenAiDecisionsClient::new(
            OpenAiDecisionsConfig {
                api_key: spec.api_key,
                base_url: spec.base_url,
                model: spec.model,
                timeout_ms: spec.timeout_ms,
            },
        )?)),
        ProviderKind::Gemini => Ok(Arc::new(GeminiDecisionsClient::new(
            GeminiDecisionsConfig {
                api_key: spec.api_key,
                base_url: spec.base_url,
                model: spec.model,
                timeout_ms: spec.timeout_ms,
            },
        )?)),
        ProviderKind::Cloudflare => {
            Ok(Arc::new(CloudflareClefClient::new(CloudflareClefConfig {
                api_key: spec.api_key,
                account_id: spec.account_id,
                base_url: spec.base_url,
                model: spec.model,
                timeout_ms: spec.timeout_ms,
            })?))
        }
        ProviderKind::OpenAiCompat => Ok(Arc::new(OpenAiCompatClient::new(OpenAiCompatConfig {
            api_key: spec.api_key,
            base_url: spec.base_url,
            model: spec.model,
            timeout_ms: spec.timeout_ms,
        })?)),
    }
}

fn env_nonempty(env: &IndexMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn opt_nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn resolve_api_key_for(
    kind: ProviderKind,
    env: &IndexMap<String, String>,
    saved: &Config,
    creds: Option<&ProviderCredentials>,
) -> Option<String> {
    if let Some(key) = env_nonempty(env, kind.api_key_env()) {
        return Some(key);
    }
    if kind == ProviderKind::Gemini
        && let Some(key) = env_nonempty(env, "GOOGLE_API_KEY")
    {
        return Some(key);
    }
    if let Some(key) = creds.and_then(|entry| opt_nonempty(entry.api_key.as_deref())) {
        return Some(key);
    }
    if kind == ProviderKind::TypeSafe {
        return opt_nonempty(saved.api_key.as_deref());
    }
    None
}

fn resolve_account_id_for(
    kind: ProviderKind,
    env: &IndexMap<String, String>,
    creds: Option<&ProviderCredentials>,
) -> Option<String> {
    if kind == ProviderKind::Cloudflare
        && let Some(account_id) = env_nonempty(env, "CLOUDFLARE_ACCOUNT_ID")
    {
        return Some(account_id);
    }
    creds.and_then(|entry| opt_nonempty(entry.account_id.as_deref()))
}

pub fn resolve_provider_spec(
    kind: Option<ProviderKind>,
    model: Option<String>,
    env: &IndexMap<String, String>,
    saved: &Config,
) -> Result<ProviderSpec, ApiError> {
    let kind = if let Some(explicit) = kind {
        explicit
    } else if let Some(raw) = env_nonempty(env, "JEV_PROVIDER") {
        ProviderKind::parse(&raw).ok_or_else(|| {
            ApiError::Config(format!(
                "Unknown provider \"{raw}\". Valid providers: typesafe, openai, gemini, cloudflare, openai-compat."
            ))
        })?
    } else if let Some(raw) = opt_nonempty(saved.default_provider.as_deref()) {
        ProviderKind::parse(&raw).ok_or_else(|| {
            ApiError::Config(format!(
                "Unknown default provider \"{raw}\" in config.json. Valid providers: typesafe, openai, gemini, cloudflare, openai-compat."
            ))
        })?
    } else {
        ProviderKind::TypeSafe
    };
    let creds = saved.providers.get(kind.as_str());
    let api_key = resolve_api_key_for(kind, env, saved, creds);
    let base_url = env_nonempty(env, kind.base_url_env())
        .or_else(|| creds.and_then(|entry| opt_nonempty(entry.base_url.as_deref())))
        .or_else(|| Some(kind.default_base_url().to_owned()));
    let model = opt_nonempty(model.as_deref())
        .or_else(|| env_nonempty(env, "JEV_MODEL"))
        .or_else(|| env_nonempty(env, kind.model_env()))
        .or_else(|| creds.and_then(|entry| opt_nonempty(entry.model.as_deref())))
        .or_else(|| Some(kind.default_model().to_owned()));
    let account_id = resolve_account_id_for(kind, env, creds);
    Ok(ProviderSpec {
        kind,
        api_key,
        base_url,
        model,
        account_id,
        timeout_ms: None,
    })
}

#[must_use]
pub fn list_provider_summaries(
    env: &IndexMap<String, String>,
    saved: &Config,
) -> Vec<ProviderSummary> {
    ProviderKind::all()
        .iter()
        .copied()
        .map(|kind| {
            let creds = saved.providers.get(kind.as_str());
            let has_key = resolve_api_key_for(kind, env, saved, creds).is_some();
            let configured = match kind {
                ProviderKind::TypeSafe | ProviderKind::OpenAi | ProviderKind::Gemini => has_key,
                ProviderKind::Cloudflare => {
                    has_key && resolve_account_id_for(kind, env, creds).is_some()
                }
                ProviderKind::OpenAiCompat => {
                    has_key
                        || env_nonempty(env, kind.base_url_env()).is_some()
                        || creds.is_some_and(|entry| !entry.is_empty())
                }
            };
            ProviderSummary {
                id: kind.as_str(),
                default_model: kind.default_model(),
                api_key_env: kind.api_key_env(),
                configured,
            }
        })
        .collect()
}

pub(crate) enum ParsedQuestion<'a> {
    Choice {
        instructions: &'a str,
        criteria: &'a Map<String, Value>,
    },
    Noul {
        instructions: &'a str,
    },
    Score {
        instructions: &'a str,
        levels: Vec<&'a str>,
    },
}

pub(crate) fn parse_questions(
    questions: &Value,
) -> Result<Vec<(&str, ParsedQuestion<'_>)>, ApiError> {
    client::validate_questions(questions)?;
    let Some(map) = questions.as_object() else {
        return Err(ApiError::Config(
            "At least one question is required.".to_owned(),
        ));
    };
    let mut parsed = Vec::with_capacity(map.len());
    for (name, question) in map {
        let Some(kind) = question.get("type").and_then(Value::as_str) else {
            return Err(ApiError::Config(format!(
                "Question \"{name}\" is missing a string `type`."
            )));
        };
        let instructions = question
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let entry = match kind {
            "choice" => {
                let Some(criteria) = question
                    .get("criteria")
                    .and_then(Value::as_object)
                    .filter(|criteria| !criteria.is_empty())
                else {
                    return Err(ApiError::Config(format!(
                        "Choice question \"{name}\" must include a non-empty `criteria` object."
                    )));
                };
                ParsedQuestion::Choice {
                    instructions,
                    criteria,
                }
            }
            "noul" => ParsedQuestion::Noul { instructions },
            "score" => {
                let Some(items) = question.get("criteria").and_then(Value::as_array) else {
                    return Err(ApiError::Config(format!(
                        "Score question \"{name}\" must include a `criteria` list."
                    )));
                };
                let mut levels = Vec::with_capacity(items.len());
                for item in items {
                    let Some(label) = item.as_str() else {
                        return Err(ApiError::Config(format!(
                            "Score question \"{name}\" has non-string level description."
                        )));
                    };
                    levels.push(label);
                }
                ParsedQuestion::Score {
                    instructions,
                    levels,
                }
            }
            other => {
                return Err(ApiError::Config(format!(
                    "Unsupported question type \"{other}\" for \"{name}\"."
                )));
            }
        };
        parsed.push((name.as_str(), entry));
    }
    Ok(parsed)
}

pub(crate) fn state_to_input(state: &Value) -> String {
    match state {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn count_float(count: usize) -> f64 {
    u32::try_from(count).map_or(f64::from(u32::MAX), f64::from)
}

pub(crate) fn clamp_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

pub(crate) fn normalize_distribution(
    keys: &[String],
    raw: &IndexMap<String, f64>,
    fallback_winner: Option<&str>,
) -> Map<String, Value> {
    let mut weights: Vec<(&String, f64)> = keys
        .iter()
        .map(|key| {
            let weight = raw
                .get(key)
                .copied()
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(0.0);
            (key, weight)
        })
        .collect();
    let total: f64 = weights.iter().map(|(_, weight)| *weight).sum();
    let mut normalized = Map::new();
    if total > 0.0 {
        for (key, weight) in weights {
            normalized.insert(key.clone(), json!(clamp_unit(weight / total)));
        }
        return normalized;
    }
    let has_fallback = fallback_winner.is_some_and(|winner| keys.iter().any(|key| key == winner));
    if has_fallback {
        for (key, _) in weights {
            let prob = if fallback_winner == Some(key.as_str()) {
                1.0
            } else {
                0.0
            };
            normalized.insert(key.clone(), json!(prob));
        }
        return normalized;
    }
    let uniform = if keys.is_empty() {
        0.0
    } else {
        1.0 / count_float(keys.len())
    };
    for (key, _) in &mut weights {
        normalized.insert((*key).clone(), json!(uniform));
    }
    normalized
}

pub(crate) fn argmax_distribution(probabilities: &Map<String, Value>) -> Option<(String, f64)> {
    probabilities
        .iter()
        .filter_map(|(key, value)| value.as_f64().map(|prob| (key, prob)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(key, prob)| (key.clone(), clamp_unit(prob)))
}

pub(crate) fn expected_score(probabilities: &Map<String, Value>, level_count: usize) -> f64 {
    (0..level_count)
        .map(|index| {
            let prob = probabilities
                .get(&index.to_string())
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            prob * count_float(index)
        })
        .sum()
}

pub(crate) fn zero_based_legend(levels: &[&str]) -> Map<String, Value> {
    levels
        .iter()
        .enumerate()
        .map(|(index, label)| (index.to_string(), json!(label)))
        .collect()
}

pub(crate) fn parse_score_index(raw: &str, count: usize) -> Option<usize> {
    let trimmed = raw.trim();
    if let Ok(index) = trimmed.parse::<usize>() {
        return (index < count).then_some(index);
    }
    let number = trimmed.parse::<f64>().ok()?;
    if !number.is_finite() || number < 0.0 || number.fract().abs() > 1e-9 {
        return None;
    }
    let rounded = number.round();
    (0..count).find(|index| (count_float(*index) - rounded).abs() <= 1e-9)
}

pub(crate) fn rounded_score_index(score: f64, level_count: usize) -> Option<usize> {
    if !score.is_finite() || level_count == 0 {
        return None;
    }
    let clamped = score.clamp(0.0, count_float(level_count - 1)).round();
    (0..level_count).find(|index| (count_float(*index) - clamped).abs() <= 1e-9)
}

pub(crate) fn usage_tokens(
    usage: Option<&Value>,
    input_keys: &[&str],
    output_keys: &[&str],
) -> (u64, u64) {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| usage.and_then(|obj| obj.get(*key)).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    (pick(input_keys), pick(output_keys))
}

pub(crate) fn build_response(
    model: String,
    answers: Map<String, Value>,
    input_tokens: u64,
    output_tokens: u64,
) -> Value {
    json!({
        "model": model,
        "answers": answers,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
        }
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(crate) struct CapturedRequest {
        pub(crate) head: String,
        pub(crate) body: Value,
    }

    pub(crate) fn reply(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn content_length(headers: &str) -> usize {
        headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    pub(crate) async fn serve(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<CapturedRequest>>) {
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
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut expected_len = None;
                loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if header_end.is_none()
                        && let Some(pos) =
                            buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let head_text = String::from_utf8_lossy(&buffer[..pos]);
                        expected_len = Some(end + content_length(&head_text));
                    }
                    if let Some(total) = expected_len
                        && buffer.len() >= total
                    {
                        break;
                    }
                }
                let (head, body_text) = match header_end {
                    Some(end) => (
                        String::from_utf8_lossy(&buffer[..end.saturating_sub(4)]).into_owned(),
                        String::from_utf8_lossy(&buffer[end..]).into_owned(),
                    ),
                    None => (String::from_utf8_lossy(&buffer).into_owned(), String::new()),
                };
                let body = serde_json::from_str(&body_text).unwrap_or(Value::Null);
                requests.push(CapturedRequest { head, body });
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
            requests
        });
        (format!("http://{address}"), handle)
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::{
        ProviderKind, ProviderSpec, build_provider, list_provider_summaries, resolve_provider_spec,
    };
    use crate::client::ApiError;
    use crate::config::{Config, ProviderCredentials};

    #[test]
    fn provider_kind_parse_and_serde_cover_canonical_names_and_aliases() {
        for kind in ProviderKind::all() {
            assert_eq!(ProviderKind::parse(kind.as_str()), Some(*kind));
            let serialized = serde_json::to_value(kind).expect("serialize ProviderKind");
            assert_eq!(
                serialized,
                serde_json::Value::String(kind.as_str().to_owned())
            );
            let deserialized: ProviderKind =
                serde_json::from_value(serialized).expect("deserialize ProviderKind");
            assert_eq!(deserialized, *kind);
        }
        assert_eq!(ProviderKind::parse("jev"), Some(ProviderKind::TypeSafe));
        assert_eq!(ProviderKind::parse("luna"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::parse("GPT-LUNA"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::parse("google"), Some(ProviderKind::Gemini));
        assert_eq!(ProviderKind::parse("cf"), Some(ProviderKind::Cloudflare));
        assert_eq!(ProviderKind::parse("clef"), Some(ProviderKind::Cloudflare));
        assert_eq!(
            ProviderKind::parse("compat"),
            Some(ProviderKind::OpenAiCompat)
        );
        assert_eq!(
            ProviderKind::parse("local"),
            Some(ProviderKind::OpenAiCompat)
        );
        assert_eq!(ProviderKind::parse("unknown"), None);
    }

    #[test]
    fn resolve_provider_spec_respects_precedence_and_legacy_typesafe_defaults() {
        let mut env = IndexMap::new();
        let legacy = Config {
            api_key: Some("ts-saved".to_owned()),
            ..Config::default()
        };
        let default_spec =
            resolve_provider_spec(None, None, &env, &legacy).expect("resolve default typesafe");
        assert_eq!(default_spec.kind, ProviderKind::TypeSafe);
        assert_eq!(default_spec.api_key.as_deref(), Some("ts-saved"));
        assert_eq!(default_spec.model.as_deref(), Some("jev-latest"));
        assert_eq!(
            default_spec.base_url.as_deref(),
            Some("https://api.typesafe.ai")
        );

        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_owned(),
            ProviderCredentials {
                api_key: Some("sk-saved".to_owned()),
                base_url: Some("https://saved.openai.test".to_owned()),
                model: Some("gpt-6-luna-saved".to_owned()),
                account_id: None,
            },
        );
        providers.insert(
            "cloudflare".to_owned(),
            ProviderCredentials {
                api_key: Some("cf-saved".to_owned()),
                base_url: None,
                model: None,
                account_id: Some("acct-saved".to_owned()),
            },
        );
        let saved = Config {
            api_key: Some("ts-saved".to_owned()),
            default_provider: Some("openai".to_owned()),
            providers,
        };
        let from_saved =
            resolve_provider_spec(None, None, &env, &saved).expect("resolve saved default");
        assert_eq!(from_saved.kind, ProviderKind::OpenAi);
        assert_eq!(from_saved.api_key.as_deref(), Some("sk-saved"));
        assert_eq!(from_saved.model.as_deref(), Some("gpt-6-luna-saved"));
        assert_eq!(
            from_saved.base_url.as_deref(),
            Some("https://saved.openai.test")
        );

        env.insert("JEV_PROVIDER".to_owned(), "gemini".to_owned());
        env.insert("GOOGLE_API_KEY".to_owned(), "google-fallback".to_owned());
        env.insert("JEV_MODEL".to_owned(), "gemini-decision-custom".to_owned());
        let from_env = resolve_provider_spec(None, None, &env, &saved).expect("resolve env gemini");
        assert_eq!(from_env.kind, ProviderKind::Gemini);
        assert_eq!(from_env.api_key.as_deref(), Some("google-fallback"));
        assert_eq!(from_env.model.as_deref(), Some("gemini-decision-custom"));

        let explicit = resolve_provider_spec(
            Some(ProviderKind::Cloudflare),
            Some("@cf/cloudflare/clef-flash".to_owned()),
            &env,
            &saved,
        )
        .expect("resolve explicit cloudflare");
        assert_eq!(explicit.kind, ProviderKind::Cloudflare);
        assert_eq!(explicit.api_key.as_deref(), Some("cf-saved"));
        assert_eq!(explicit.account_id.as_deref(), Some("acct-saved"));
        assert_eq!(explicit.model.as_deref(), Some("@cf/cloudflare/clef-flash"));

        env.insert("JEV_PROVIDER".to_owned(), "bogus".to_owned());
        assert!(matches!(
            resolve_provider_spec(None, None, &env, &saved),
            Err(ApiError::Config(_))
        ));
    }

    #[test]
    fn list_provider_summaries_reports_configured_state_and_build_provider_constructs_all() {
        let mut env = IndexMap::new();
        env.insert("OPENAI_API_KEY".to_owned(), "sk-1".to_owned());
        env.insert("CLOUDFLARE_API_TOKEN".to_owned(), "cf-1".to_owned());
        env.insert("CLOUDFLARE_ACCOUNT_ID".to_owned(), "acct-1".to_owned());
        env.insert(
            "OPENAI_COMPAT_BASE_URL".to_owned(),
            "http://127.0.0.1:9000".to_owned(),
        );
        let saved = Config {
            api_key: Some("ts-1".to_owned()),
            ..Config::default()
        };
        let summaries = list_provider_summaries(&env, &saved);
        assert_eq!(summaries.len(), 5);
        assert!(summaries[0].configured);
        assert!(summaries[1].configured);
        assert!(!summaries[2].configured);
        assert!(summaries[3].configured);
        assert!(summaries[4].configured);

        for kind in ProviderKind::all() {
            let spec = ProviderSpec {
                kind: *kind,
                api_key: (*kind != ProviderKind::OpenAiCompat).then(|| "test-key".to_owned()),
                base_url: Some("http://127.0.0.1:1".to_owned()),
                model: Some(kind.default_model().to_owned()),
                account_id: (*kind == ProviderKind::Cloudflare).then(|| "acct-1".to_owned()),
                timeout_ms: Some(1_000),
            };
            assert!(build_provider(spec).is_ok(), "failed to build {kind}");
        }
    }
}
