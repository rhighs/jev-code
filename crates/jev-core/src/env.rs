use std::path::Path;

use indexmap::IndexMap;

pub const PROJECT_ENV_ALLOWLIST: [&str; 4] = [
    "TYPESAFE_API_KEY",
    "TYPESAFE_DEFAULT_MODEL",
    "TYPESAFE_LOG_LEVEL",
    "NO_COLOR",
];
const SECRET_ENV: [&str; 2] = ["TYPESAFE_API_KEY", "JEV_GENERATION_API_KEY"];

fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn strip_unquoted_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for index in 1..bytes.len() {
        if bytes[index] == b'#' && bytes[index - 1].is_ascii_whitespace() {
            return &value[..index];
        }
    }
    value
}

#[must_use]
pub fn parse_dotenv(text: &str) -> IndexMap<String, String> {
    let mut parsed = IndexMap::new();
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some(equals) = line.find('=').filter(|index| *index >= 1) else {
            continue;
        };
        let key = line[..equals].trim();
        if !valid_key(key) {
            continue;
        }
        let value = line[equals + 1..].trim();
        let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            unescape_double(&value[1..value.len() - 1])
        } else if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
            value[1..value.len() - 1].to_owned()
        } else {
            strip_unquoted_comment(value).trim().to_owned()
        };
        parsed.insert(key.to_owned(), value);
    }
    parsed
}

fn unescape_double(value: &str) -> String {
    let steps: [(&str, &str); 5] = [
        ("\\n", "\n"),
        ("\\r", "\r"),
        ("\\t", "\t"),
        ("\\\"", "\""),
        ("\\\\", "\\"),
    ];
    steps
        .iter()
        .fold(value.to_owned(), |text, (from, to)| text.replace(from, to))
}

pub fn load_project_env(dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    let text = match std::fs::read_to_string(dir.join(".env")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(parse_dotenv(&text)
        .into_iter()
        .filter(|(key, _)| PROJECT_ENV_ALLOWLIST.contains(&key.as_str()))
        .collect())
}

#[must_use]
pub fn sanitized_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(key, _)| !SECRET_ENV.contains(&key.as_str()))
        .collect()
}

pub fn sanitize_command(command: &mut tokio::process::Command) {
    command.env_clear().envs(sanitized_env());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_parses_quotes_exports_and_comments() {
        let parsed = parse_dotenv(
            "# c\nexport A=1\nB=\"x\\ny\"\nC='raw # kept'\nD=value # dropped\n1E=bad\nF\n",
        );
        assert_eq!(parsed.get("A").map(String::as_str), Some("1"));
        assert_eq!(parsed.get("B").map(String::as_str), Some("x\ny"));
        assert_eq!(parsed.get("C").map(String::as_str), Some("raw # kept"));
        assert_eq!(parsed.get("D").map(String::as_str), Some("value"));
        assert!(!parsed.contains_key("1E"));
        assert!(!parsed.contains_key("F"));
    }

    #[test]
    fn project_env_applies_only_allowlisted_keys() {
        let dir =
            tempfile::tempdir().unwrap_or_else(|error| std::panic::panic_any(error.to_string()));
        std::fs::write(dir.path().join(".env"), "TYPESAFE_API_KEY=k\nPATH=/evil\n")
            .unwrap_or_default();
        let applied = load_project_env(dir.path()).unwrap_or_default();
        assert_eq!(
            applied,
            vec![("TYPESAFE_API_KEY".to_owned(), "k".to_owned())]
        );
    }
}
