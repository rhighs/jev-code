use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use jev_sdk::{Error, Result, Signal};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decisions::{Decisions, State};
use crate::generation::GenerateOptions;
use crate::lang;
use crate::pattern::Pattern;
use crate::python_ast;
use crate::run_context::RunContext;
use crate::tools;
use crate::workspace;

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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Installed {
    pub id: String,
    pub module: String,
}

#[derive(Deserialize, Serialize)]
struct InstalledConfig {
    version: u64,
    adapters: Vec<Installed>,
}

pub async fn list_installed_ast_config(root: &Path) -> Result<Vec<Installed>> {
    let path = workspace::resolve_workspace_path(root, ".jev/asts.json", false)?;
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let config: InstalledConfig = serde_json::from_str(&raw)
        .map_err(|_| Error::failed("Invalid .jev/asts.json configuration."))?;
    if config.version != 1 || config.adapters.len() > 64 {
        return Err(Error::failed("Invalid .jev/asts.json configuration."));
    }

    Ok(config.adapters)
}

pub fn load_ast_module(specifier: &str) -> Result<Vec<AstAdapter>> {
    let Some(id) = specifier.strip_prefix("builtin:") else {
        return Err(Error::failed(format!(
            "JavaScript AST adapter modules are not supported by the Rust build: {specifier}. Use a bundled adapter or register a Rust adapter through AstRegistry::register()."
        )));
    };
    let bundled = bundled_ast_adapters();
    let available = bundled
        .iter()
        .map(|adapter| adapter.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let adapter = bundled
        .into_iter()
        .find(|adapter| adapter.id == id)
        .ok_or_else(|| {
            Error::failed(format!(
                "Unknown bundled AST adapter: {id}. Bundled: {available}."
            ))
        })?;

    Ok(vec![adapter])
}

pub async fn load_installed_asts(root: &Path) -> Result<Vec<AstAdapter>> {
    for entry in list_installed_ast_config(root).await? {
        if !load_ast_module(&entry.module)?
            .iter()
            .any(|adapter| adapter.id == entry.id)
        {
            return Err(Error::failed(format!(
                "Installed AST adapter {} is missing from {}.",
                entry.id, entry.module
            )));
        }
    }

    Ok(Vec::new())
}

pub async fn install_ast_module(_root: &Path, specifier: &str) -> Result<Vec<String>> {
    Ok(load_ast_module(specifier)?
        .into_iter()
        .map(|adapter| adapter.id)
        .collect())
}

pub async fn remove_ast_adapter(root: &Path, id: &str) -> Result<()> {
    let path = workspace::resolve_workspace_path(root, ".jev/asts.json", false)?;
    let directory = path
        .parent()
        .ok_or_else(|| Error::failed("Missing AST configuration directory."))?;
    tokio::fs::create_dir_all(directory).await?;
    let lock_path = workspace::resolve_workspace_path(root, ".jev/asts.lock", false)?;
    let lock = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path).await
        .map_err(|error| Error::from(error).with_message("AST configuration is busy or inaccessible; retry after the other install finishes."))?;
    let result = async {
        let mut entries = list_installed_ast_config(root).await?;
        if !entries.iter().any(|entry| entry.id == id) {
            return Err(Error::failed(format!("No installed AST adapter: {id}")));
        }
        entries.retain(|entry| entry.id != id);
        let config = InstalledConfig {
            version: 1,
            adapters: entries,
        };
        let raw = format!("{}\n", serde_json::to_string_pretty(&config)?);
        tools::atomic_write(&path, &raw, &Signal::never()).await
    }
    .await;
    drop(lock);
    let cleanup = tokio::fs::remove_file(lock_path).await;
    result?;
    cleanup?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bundled_installs_do_not_create_configuration() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert_eq!(
            install_ast_module(root.path(), "builtin:typescript").await?,
            ["typescript"]
        );
        assert!(!root.path().join(".jev").exists());
        assert!(load_installed_asts(root.path()).await?.is_empty());
        let failure = install_ast_module(root.path(), "./json.mjs")
            .await
            .err()
            .ok_or_else(|| Error::failed("Expected an unsupported module error."))?;
        assert!(
            failure
                .to_string()
                .contains("not supported by the Rust build")
        );
        assert!(!root.path().join(".jev").exists());

        Ok(())
    }
}
