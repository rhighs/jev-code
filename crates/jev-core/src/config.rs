use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const NO_KEY: &str = "No API key. Run `jev-code login`, or set TYPESAFE_API_KEY.";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl ProviderCredentials {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.api_key.is_none()
            && self.base_url.is_none()
            && self.model.is_none()
            && self.account_id.is_none()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub providers: IndexMap<String, ProviderCredentials>,
}

pub fn config_dir(env: &IndexMap<String, String>) -> PathBuf {
    if let Some(path) = env.get("JEV_CODE_CONFIG_DIR") {
        return PathBuf::from(path);
    }
    env.get("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || std::env::home_dir().unwrap_or_default().join(".config"),
            PathBuf::from,
        )
        .join("jev-code")
}

pub fn config_path(env: &IndexMap<String, String>) -> PathBuf {
    config_dir(env).join("config.json")
}

fn nonempty_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub fn read_config(env: &IndexMap<String, String>) -> io::Result<Config> {
    let text = match std::fs::read_to_string(config_path(env)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error),
    };
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut providers = IndexMap::new();
    if let Some(entries) = parsed.get("providers").and_then(Value::as_object) {
        for (name, entry) in entries {
            if name.is_empty() || !entry.is_object() {
                continue;
            }
            let credentials = ProviderCredentials {
                api_key: nonempty_string(entry, "apiKey"),
                base_url: nonempty_string(entry, "baseUrl"),
                model: nonempty_string(entry, "model"),
                account_id: nonempty_string(entry, "accountId"),
            };
            if !credentials.is_empty() {
                providers.insert(name.clone(), credentials);
            }
        }
    }
    Ok(Config {
        api_key: nonempty_string(&parsed, "apiKey"),
        default_provider: nonempty_string(&parsed, "defaultProvider"),
        providers,
    })
}

pub fn write_secret_json(
    path: &Path,
    value: &impl Serialize,
    env: &IndexMap<String, String>,
) -> io::Result<PathBuf> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(config_dir(env))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temporary.write_all(&bytes)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(path.to_owned())
}

pub fn write_config(config: &Config, env: &IndexMap<String, String>) -> io::Result<PathBuf> {
    write_secret_json(&config_path(env), config, env)
}

struct RawMode {
    was_raw: bool,
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if !self.was_raw {
            let _ = terminal::disable_raw_mode();
        }
    }
}

pub fn prompt_secret(question: &str) -> io::Result<Option<String>> {
    if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return Ok(None);
    }
    let mut out = io::stderr().lock();
    out.write_all(question.as_bytes())?;
    out.flush()?;
    let mode = RawMode {
        was_raw: terminal::is_raw_mode_enabled()?,
    };
    terminal::enable_raw_mode()?;
    let result = read_secret();
    drop(mode);
    out.write_all(b"\n")?;
    result
}

fn read_secret() -> io::Result<Option<String>> {
    let mut text = String::new();
    loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(None);
            }
            KeyCode::Enter => return Ok((!text.trim().is_empty()).then(|| text.trim().to_owned())),
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(ch)
                if !ch.is_control() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                text.push(ch)
            }
            _ => {}
        }
    }
}

pub async fn resolve_api_key<F, Fut>(
    ask: F,
    env: &IndexMap<String, String>,
) -> io::Result<Option<String>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = io::Result<Option<String>>>,
{
    if let Some(key) = env.get("TYPESAFE_API_KEY").filter(|key| !key.is_empty()) {
        return Ok(Some(key.clone()));
    }
    let mut config = read_config(env)?;
    if config.api_key.is_some() {
        return Ok(config.api_key);
    }
    let key = ask().await?.filter(|key| !key.is_empty());
    if key.is_some() {
        config.api_key.clone_from(&key);
        write_config(&config, env)?;
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use indexmap::IndexMap;

    use super::{
        Config, ProviderCredentials, config_dir, config_path, read_config, resolve_api_key,
        write_config, write_secret_json,
    };

    fn env(root: &Path) -> IndexMap<String, String> {
        [(
            "JEV_CODE_CONFIG_DIR".to_owned(),
            root.to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect()
    }

    #[test]
    fn config_is_private_atomic_and_reads_back() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let env = env(&root.path().join("nested"));
        assert_eq!(read_config(&env)?, Config::default());
        let config = Config {
            api_key: Some("k1".to_owned()),
            ..Config::default()
        };
        let path = write_config(&config, &env)?;
        assert_eq!(path, config_path(&env));
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(config_dir(&env))?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(read_config(&env)?, config);
        assert!(std::fs::read_to_string(&path)?.contains("\"apiKey\": \"k1\""));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        write_config(
            &Config {
                api_key: Some("k2".to_owned()),
                ..Config::default()
            },
            &env,
        )?;
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(config_dir(&env))?.count(), 1);
        Ok(())
    }

    #[test]
    fn xdg_is_used_without_an_override_and_empty_overrides_are_preserved() {
        let mut env = IndexMap::new();
        env.insert("XDG_CONFIG_HOME".to_owned(), "/x".to_owned());
        assert_eq!(config_path(&env), Path::new("/x/jev-code/config.json"));
        env.insert("JEV_CODE_CONFIG_DIR".to_owned(), String::new());
        assert_eq!(config_path(&env), Path::new("config.json"));
    }

    #[tokio::test]
    async fn resolution_prefers_environment_then_saved_key_then_asks_once_and_saves()
    -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut env = env(root.path());
        let asked = Cell::new(0);
        let ask = || async {
            asked.set(asked.get() + 1);
            Ok(Some("typed".to_owned()))
        };
        env.insert("TYPESAFE_API_KEY".to_owned(), "env".to_owned());
        assert_eq!(resolve_api_key(ask, &env).await?.as_deref(), Some("env"));
        assert_eq!(asked.get(), 0);
        env.shift_remove("TYPESAFE_API_KEY");
        assert_eq!(resolve_api_key(ask, &env).await?.as_deref(), Some("typed"));
        assert_eq!(asked.get(), 1);
        assert_eq!(read_config(&env)?.api_key.as_deref(), Some("typed"));
        assert_eq!(resolve_api_key(ask, &env).await?.as_deref(), Some("typed"));
        assert_eq!(asked.get(), 1);
        let empty = tempfile::tempdir()?;
        let empty_env = self::env(empty.path());
        assert_eq!(
            resolve_api_key(|| async { Ok(None) }, &empty_env).await?,
            None
        );
        assert_eq!(read_config(&empty_env)?, Config::default());
        assert!(!config_path(&empty_env).exists());
        Ok(())
    }

    #[test]
    fn reads_only_nonempty_string_keys_and_does_not_hide_invalid_json_or_io_errors()
    -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let env = env(root.path());
        write_secret_json(
            &config_path(&env),
            &serde_json::json!({"apiKey": "k1", "obsolete": true}),
            &env,
        )?;
        assert_eq!(read_config(&env)?.api_key.as_deref(), Some("k1"));
        for value in [
            "null",
            "[]",
            "false",
            "42",
            r#"{"apiKey": 1}"#,
            r#"{"apiKey": ""}"#,
        ] {
            std::fs::write(config_path(&env), value)?;
            assert_eq!(read_config(&env)?, Config::default());
        }
        std::fs::write(config_path(&env), "{")?;
        assert!(read_config(&env).is_err());
        let directory_env = self::env(&root.path().join("directory"));
        std::fs::create_dir_all(config_path(&directory_env))?;
        assert!(read_config(&directory_env).is_err());
        Ok(())
    }

    #[test]
    fn multi_provider_config_round_trips_and_preserves_legacy_api_key() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let env = env(root.path());
        let mut providers = IndexMap::new();
        providers.insert(
            "openai".to_owned(),
            ProviderCredentials {
                api_key: Some("sk-openai".to_owned()),
                base_url: Some("https://proxy.example".to_owned()),
                model: Some("gpt-6-luna".to_owned()),
                account_id: None,
            },
        );
        providers.insert(
            "cloudflare".to_owned(),
            ProviderCredentials {
                api_key: Some("cf-token".to_owned()),
                base_url: None,
                model: Some("@cf/cloudflare/clef-flash".to_owned()),
                account_id: Some("acct-123".to_owned()),
            },
        );
        let config = Config {
            api_key: Some("ts-legacy".to_owned()),
            default_provider: Some("openai".to_owned()),
            providers,
        };
        let path = write_config(&config, &env)?;
        let raw = std::fs::read_to_string(&path)?;
        assert!(raw.contains("\"apiKey\": \"ts-legacy\""));
        assert!(raw.contains("\"defaultProvider\": \"openai\""));
        assert!(raw.contains("\"accountId\": \"acct-123\""));
        assert_eq!(read_config(&env)?, config);
        write_secret_json(
            &config_path(&env),
            &serde_json::json!({
                "apiKey": "ts-only",
                "defaultProvider": "",
                "providers": {
                    "openai": { "apiKey": "", "model": 123 },
                    "broken": "nope"
                }
            }),
            &env,
        )?;
        assert_eq!(
            read_config(&env)?,
            Config {
                api_key: Some("ts-only".to_owned()),
                ..Config::default()
            }
        );
        Ok(())
    }
}
