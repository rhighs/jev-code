use std::sync::Arc;

use futures_util::future::BoxFuture;
use jev_sdk::{Error, Result, Signal};
use serde_json::Value;

use crate::decisions::{Decisions, State};
use crate::generation::GenerateOptions;
use crate::lang;
use crate::pattern::Pattern;
use crate::python_ast;
use crate::run_context::RunContext;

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

static ADAPTER_ID: Pattern = Pattern::new(r"^[a-z][a-z0-9-]{0,63}$");
static EXTENSION: Pattern = Pattern::new(r"^\.[a-z0-9]+$");
static LANGUAGE: Pattern = Pattern::new(r"^[a-z][a-z0-9-]*$");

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
    lang::index::bundled_dialects()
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
    pub fn new(adapters: Vec<AstAdapter>, bundled: bool) -> Result<Self> {
        let mut registry = if bundled {
            Self::default()
        } else {
            Self {
                adapters: vec![python_ast_adapter()],
            }
        };
        for adapter in adapters {
            registry.register(adapter)?;
        }
        Ok(registry)
    }

    pub fn register(&mut self, adapter: AstAdapter) -> Result<()> {
        if !ADAPTER_ID.is_match(&adapter.id) {
            return Err(Error::failed("AST adapter requires a valid id."));
        }
        if self
            .adapters
            .iter()
            .any(|existing| existing.id == adapter.id)
        {
            return Err(Error::failed(format!(
                "Duplicate AST adapter: {}",
                adapter.id
            )));
        }
        if adapter.extensions.is_empty()
            || adapter
                .extensions
                .iter()
                .any(|ext| !EXTENSION.is_match(ext))
        {
            return Err(Error::failed(format!(
                "Invalid AST extensions: {}",
                adapter.id
            )));
        }
        if adapter.languages.is_empty()
            || adapter
                .languages
                .iter()
                .any(|language| !LANGUAGE.is_match(language))
        {
            return Err(Error::failed(format!(
                "Invalid AST languages: {}",
                adapter.id
            )));
        }
        for existing in &self.adapters {
            if adapter
                .extensions
                .iter()
                .any(|ext| existing.extensions.contains(ext))
            {
                return Err(Error::failed(format!(
                    "Conflicting AST extension: {} and {}",
                    adapter.id, existing.id
                )));
            }
            if adapter
                .languages
                .iter()
                .any(|language| existing.languages.contains(language))
            {
                return Err(Error::failed(format!(
                    "Conflicting AST language: {} and {}",
                    adapter.id, existing.id
                )));
            }
        }
        self.adapters.push(adapter);
        Ok(())
    }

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
