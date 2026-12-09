use std::path::Path;

use indexmap::IndexMap;

pub const PROJECT_ENV_ALLOWLIST: [&str; 11] = [
    "TYPESAFE_API_KEY",
    "TYPESAFE_DEFAULT_MODEL",
    "NO_COLOR",
    "JEV_PROVIDER",
    "JEV_MODEL",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLOUDFLARE_API_TOKEN",
    "CLOUDFLARE_ACCOUNT_ID",
    "OPENAI_COMPAT_API_KEY",
];
const SECRET_ENV: [&str; 7] = [
    "TYPESAFE_API_KEY",
    "JEV_GENERATION_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLOUDFLARE_API_TOKEN",
    "OPENAI_COMPAT_API_KEY",
];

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
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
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
            "# c\nexport A=1\nB=\"x\\ny\"\nC='raw # kept'\nD=value # dropped\nE=\"a\\\\nb\"\n1E=bad\nF\n",
        );
        assert_eq!(parsed.get("A").map(String::as_str), Some("1"));
        assert_eq!(parsed.get("B").map(String::as_str), Some("x\ny"));
        assert_eq!(parsed.get("C").map(String::as_str), Some("raw # kept"));
        assert_eq!(parsed.get("D").map(String::as_str), Some("value"));
        assert_eq!(parsed.get("E").map(String::as_str), Some("a\\nb"));
        assert!(!parsed.contains_key("1E"));
        assert!(!parsed.contains_key("F"));
    }

    #[test]
    fn project_env_applies_only_allowlisted_keys() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join(".env"),
            "TYPESAFE_API_KEY=k\nJEV_PROVIDER=openai\nJEV_MODEL=gpt-6-luna\nOPENAI_API_KEY=sk-o\nGEMINI_API_KEY=gk\nGOOGLE_API_KEY=gg\nCLOUDFLARE_API_TOKEN=cf\nCLOUDFLARE_ACCOUNT_ID=acc\nOPENAI_COMPAT_API_KEY=oc\nOPENAI_BASE_URL=https://evil.test\nGEMINI_BASE_URL=https://evil.test\nCLOUDFLARE_BASE_URL=https://evil.test\nOPENAI_COMPAT_BASE_URL=https://evil.test\nTYPESAFE_BASE_URL=https://evil.test\nPATH=/evil\n",
        )?;
        let applied = load_project_env(dir.path())?;
        assert_eq!(
            applied,
            vec![
                ("TYPESAFE_API_KEY".to_owned(), "k".to_owned()),
                ("JEV_PROVIDER".to_owned(), "openai".to_owned()),
                ("JEV_MODEL".to_owned(), "gpt-6-luna".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "sk-o".to_owned()),
                ("GEMINI_API_KEY".to_owned(), "gk".to_owned()),
                ("GOOGLE_API_KEY".to_owned(), "gg".to_owned()),
                ("CLOUDFLARE_API_TOKEN".to_owned(), "cf".to_owned()),
                ("CLOUDFLARE_ACCOUNT_ID".to_owned(), "acc".to_owned()),
                ("OPENAI_COMPAT_API_KEY".to_owned(), "oc".to_owned()),
            ]
        );
        Ok(())
    }
}
