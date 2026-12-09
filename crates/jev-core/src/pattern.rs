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
