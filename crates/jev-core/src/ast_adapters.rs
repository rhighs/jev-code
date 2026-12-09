use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::decisions::{Decisions, State};
use crate::error::Result;
use crate::generation::GenerateOptions;
use crate::lang;
use crate::python_ast;
use crate::run_context::RunContext;
use crate::signal::Signal;

pub type GenerateHook = Arc<
    dyn for<'a> Fn(
            &'a Decisions,
            &'a State,
            &'a str,
            &'a GenerateOptions,
        ) -> BoxFuture<'a, Result<String>>
        + Send
        + Sync,
>;
pub type ValidateHook = Arc<
    dyn for<'a> Fn(&'a str, &'a Signal, &'a RunContext) -> BoxFuture<'a, Result<()>> + Send + Sync,
>;
pub type ValidateProjectHook = Arc<
    dyn for<'a> Fn(
            &'a indexmap::IndexMap<String, String>,
            &'a Signal,
            &'a RunContext,
        ) -> BoxFuture<'a, Result<()>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct ProjectAdapter {
    pub generate: GenerateHook,
    pub validate: ValidateProjectHook,
}

#[derive(Clone)]
pub struct AstAdapter {
    pub id: String,
    pub extensions: Vec<String>,
    pub languages: Vec<String>,
    pub generate: GenerateHook,
    pub validate: ValidateHook,
    pub project: Option<ProjectAdapter>,
}

#[must_use]
pub fn python_ast_adapter() -> AstAdapter {
    AstAdapter {
        id: "python".to_owned(),
        extensions: vec![".py".to_owned()],
        languages: vec!["python".to_owned()],
        generate: Arc::new(|decisions, state, field, options| {
            Box::pin(python_ast::generate_python_ast(
                decisions, state, field, options,
            ))
        }),
        validate: Arc::new(|source, signal, context| {
            Box::pin(python_ast::validate_python_source(source, signal, context))
        }),
        project: Some(ProjectAdapter {
            generate: Arc::new(|decisions, state, field, options| {
                Box::pin(python_ast::generate_python_project(
                    decisions, state, field, options,
                ))
            }),
            validate: Arc::new(|files, signal, context| {
                Box::pin(python_ast::validate_python_project(
                    files, signal, None, context,
                ))
            }),
        }),
    }
}

#[must_use]
pub fn bundled_ast_adapters() -> Vec<AstAdapter> {
    lang::bundled_dialects()
        .into_iter()
        .map(|dialect| {
            let id = dialect.id.to_owned();
            let extensions = dialect
                .extensions
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            let languages = dialect
                .languages
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            let validate = dialect.validate;
            let dialect = Arc::new(dialect);
            AstAdapter {
                id,
                extensions,
                languages,
                generate: Arc::new(move |decisions, state, field, options| {
                    let dialect = Arc::clone(&dialect);
                    Box::pin(async move {
                        lang::core::generate_program(&dialect, decisions, state, field, options)
                            .await
                    })
                }),
                validate: Arc::new(move |source, signal, _context| validate(source, signal)),
                project: None,
            }
        })
        .collect()
}

#[derive(Clone)]
pub struct AstRegistry {
    adapters: Vec<AstAdapter>,
}

impl Default for AstRegistry {
    fn default() -> Self {
        Self {
            adapters: std::iter::once(python_ast_adapter())
                .chain(bundled_ast_adapters())
                .collect(),
        }
    }
}

impl AstRegistry {
    #[must_use]
    pub fn list(&self) -> Vec<AstAdapter> {
        self.adapters.clone()
    }

    #[must_use]
    pub fn resolve(&self, state: &State) -> Option<AstAdapter> {
        if let Some(path) = state
            .get("argumentsSoFar")
            .and_then(|args| args.get("path"))
            .and_then(Value::as_str)
        {
            let path = path.to_lowercase();
            return self
                .adapters
                .iter()
                .find(|adapter| adapter.extensions.iter().any(|ext| path.ends_with(ext)))
                .cloned();
        }
        let task = state.get("task");
        let prompt = task
            .and_then(|task| task.get("prompt"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let updates = task
            .and_then(|task| task.get("updates"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        let prompt = std::iter::once(prompt)
            .chain(updates)
            .collect::<Vec<_>>()
            .join("\n")
            .to_lowercase();
        let mut best = None;
        let mut last = None;
        for adapter in &self.adapters {
            for language in &adapter.languages {
                for (index, _) in prompt.match_indices(language) {
                    let word =
                        |character: char| character.is_ascii_alphanumeric() || character == '_';
                    let before = prompt[..index].chars().next_back();
                    let after = prompt[index + language.len()..].chars().next();
                    if !before.is_some_and(word)
                        && !after.is_some_and(word)
                        && last.is_none_or(|last| index > last)
                    {
                        best = Some(adapter);
                        last = Some(index);
                    }
                }
            }
            for extension in &adapter.extensions {
                if let Some(index) = prompt.rfind(extension)
                    && last.is_none_or(|last| index > last)
                {
                    best = Some(adapter);
                    last = Some(index);
                }
            }
        }
        best.cloned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::AstRegistry;
    use crate::decisions::State;

    fn state(value: Value) -> State {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn path_overrides_prompt_and_unknown_extensions_do_not_fall_back_to_prompt() {
        let registry = AstRegistry::default();
        assert_eq!(
            registry
                .resolve(&state(json!({
                    "task": { "prompt": "Write a Python script" },
                    "argumentsSoFar": { "path": "main.rs" }
                })))
                .map(|adapter| adapter.id),
            Some("rust".to_owned())
        );
        assert!(
            registry
                .resolve(&state(json!({
                    "task": { "prompt": "Write Python output to data.txt" },
                    "argumentsSoFar": { "path": "data.txt" }
                })))
                .is_none()
        );
        assert_eq!(
            registry
                .resolve(&state(json!({
                    "task": { "prompt": "Start with Python", "updates": ["Actually write Ruby"] }
                })))
                .map(|adapter| adapter.id),
            Some("ruby".to_owned())
        );
        assert!(
            registry
                .resolve(&state(json!({
                    "task": { "prompt": "Check cargo and rustfmt" }
                })))
                .is_none()
        );
    }
}
