use std::sync::OnceLock;

use regex::{Captures, Regex};

pub struct Pattern {
    source: &'static str,
    regex: OnceLock<Option<Regex>>,
}

impl Pattern {
    #[must_use]
    pub const fn new(source: &'static str) -> Self {
        Self {
            source,
            regex: OnceLock::new(),
        }
    }

    fn get(&self) -> Option<&Regex> {
        self.regex
            .get_or_init(|| Regex::new(self.source).ok())
            .as_ref()
    }

    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        self.get().is_some_and(|regex| regex.is_match(text))
    }

    #[must_use]
    pub fn find_all<'t>(&self, text: &'t str) -> Vec<&'t str> {
        self.get()
            .map(|regex| regex.find_iter(text).map(|found| found.as_str()).collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn captures<'t>(&self, text: &'t str) -> Vec<Captures<'t>> {
        self.get()
            .map(|regex| regex.captures_iter(text).collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn first_group<'t>(&self, text: &'t str) -> Vec<&'t str> {
        self.captures(text)
            .iter()
            .filter_map(|found| {
                found
                    .iter()
                    .skip(1)
                    .flatten()
                    .next()
                    .map(|group| group.as_str())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_find_and_capture_the_first_present_group() {
        static QUOTED: Pattern = Pattern::new(r#"`([^`]+)`|"([^"]+)""#);
        assert!(QUOTED.is_match("say \"hi\""));
        assert_eq!(QUOTED.find_all("`a` \"b\""), ["`a`", "\"b\""]);
        assert_eq!(QUOTED.first_group("`a` \"b\""), ["a", "b"]);
        assert!(!Pattern::new("(").is_match("("));
    }
}
