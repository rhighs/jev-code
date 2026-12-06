use std::sync::Arc;

use futures_util::future::BoxFuture;
use jev_sdk::Result;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::Value;

use crate::decisions::State;
use crate::grid::SyntaxIssue;
use crate::pattern::Pattern;
use crate::run_context::RunContext;
use crate::types::{TextChange, TextProgress};

pub type NoteHook = Arc<dyn Fn(String) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type TextHook = Arc<dyn Fn(TextUpdate) -> BoxFuture<'static, Result<()>> + Send + Sync>;

static SCRIPT_PATH: Pattern = Pattern::new(r"\.[cm]?[jt]sx?$");

#[derive(Clone, Debug, PartialEq)]
pub struct TextUpdate {
    pub field: String,
    pub value: String,
    pub done: bool,
    pub change: Option<TextChange>,
    pub progress: Option<TextProgress>,
}

#[derive(Clone, Default)]
pub struct GenerateOptions {
    pub max_steps: usize,
    pub max_bytes: usize,
    pub allow_empty: bool,
    pub fragments: Vec<String>,
    pub experimental_grid: bool,
    pub grid_batch_size: Option<usize>,
    pub concurrency: Option<usize>,
    pub search_width: Option<usize>,
    pub context: Option<RunContext>,
    pub note: Option<NoteHook>,
    pub on_text: Option<TextHook>,
}

impl GenerateOptions {
    pub async fn emit(&self, update: TextUpdate) -> Result<()> {
        match &self.on_text {
            Some(on_text) => on_text(update).await,
            None => Ok(()),
        }
    }

    pub async fn note(&self, message: String) -> Result<()> {
        match &self.note {
            Some(note) => note(message).await,
            None => Ok(()),
        }
    }
}

#[must_use]
pub fn is_script_path(path: &str) -> bool {
    SCRIPT_PATH.is_match(path)
}

#[must_use]
pub fn script_diagnostics(path: &str, text: &str) -> Vec<SyntaxIssue> {
    let Ok(source_type) = SourceType::from_path(path) else {
        return Vec::new();
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    parsed
        .errors
        .iter()
        .take(5)
        .map(|error| SyntaxIssue {
            message: error.message.to_string(),
            offset: error
                .labels
                .as_ref()
                .and_then(|labels| labels.first())
                .map_or(text.len(), |label| label.offset()),
        })
        .collect()
}

#[must_use]
pub fn syntax_feedback(state: &State, field: &str, text: &str) -> Vec<SyntaxIssue> {
    let path = state
        .get("argumentsSoFar")
        .and_then(|args| args.get("path"))
        .and_then(Value::as_str);
    match path {
        Some(path) if field == "content" && is_script_path(path) && !text.is_empty() => {
            script_diagnostics(path, text)
        }
        _ => Vec::new(),
    }
}
