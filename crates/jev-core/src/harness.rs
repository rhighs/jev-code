use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use jev_sdk::{DecisionProvider, Error, Result, Signal};
use serde::Serialize;

use crate::ast_adapters::{AstAdapter, AstRegistry};
use crate::decision_context;
use crate::pattern::Pattern;
use crate::run_context::DecisionSeed;
use crate::tools;
use crate::types::{FieldKind, HarnessEvent, RunResult, RunStatus, Tool, ToolArgs, ToolRecord};

mod events;
mod repair;
mod run;
mod turn;

#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod repair_limit_tests;
#[cfg(test)]
mod repair_tests;
#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod tests;

pub const DEFAULT_LIMITS: HarnessLimits = HarnessLimits {
    max_turns: 50,
    max_requests: 512,
    max_generation_steps: 256,
    max_run_ms: 300_000,
};

static TOOL_NAME: Pattern = Pattern::new(r"^[a-z][a-z0-9_]{0,63}$");
static FIELD_NAME: Pattern = Pattern::new(r"^[a-z][a-z0-9_]*$");

pub type EventHook = Arc<dyn Fn(HarnessEvent) -> BoxFuture<'static, Result<()>> + Send + Sync>;
pub type AuthorizeHook =
    Arc<dyn Fn(Tool, ToolArgs, Signal) -> BoxFuture<'static, Result<bool>> + Send + Sync>;
pub type VerifyHook =
    Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Result<Verification>> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessLimits {
    pub max_turns: u64,
    pub max_requests: u64,
    pub max_generation_steps: usize,
    pub max_run_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub enum JournalDirectory {
    #[default]
    Default,
    Disabled,
    Directory(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    pub ok: bool,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct ResumeSeed {
    pub from: String,
    pub turn: u64,
    pub turns: u64,
    pub requests: u64,
    pub records: Vec<ToolRecord>,
    pub plan: String,
    pub decisions: Vec<DecisionSeed>,
}

pub struct HarnessOptions {
    pub workspace: PathBuf,
    pub provider: Arc<dyn DecisionProvider>,
    pub tools: Option<Vec<Tool>>,
    pub ast_adapters: Vec<AstAdapter>,
    pub bundled_asts: bool,
    pub experimental_grid: bool,
    pub max_turns: u64,
    pub max_requests: u64,
    pub max_generation_steps: usize,
    pub grid_batch_size: usize,
    pub concurrency: usize,
    pub search_width: usize,
    pub max_run_ms: u64,
    pub completion_threshold: Option<f64>,
    pub allow_outside_workspace: bool,
    pub journal_directory: JournalDirectory,
    pub resume: Option<ResumeSeed>,
    pub on_event: Option<EventHook>,
    pub authorize: Option<AuthorizeHook>,
    pub verify: Option<VerifyHook>,
}

impl HarnessOptions {
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>, provider: Arc<dyn DecisionProvider>) -> Self {
        Self {
            workspace: workspace.into(),
            provider,
            tools: None,
            ast_adapters: Vec::new(),
            bundled_asts: true,
            experimental_grid: false,
            max_turns: DEFAULT_LIMITS.max_turns,
            max_requests: DEFAULT_LIMITS.max_requests,
            max_generation_steps: DEFAULT_LIMITS.max_generation_steps,
            grid_batch_size: 8,
            concurrency: 4,
            search_width: 1,
            max_run_ms: DEFAULT_LIMITS.max_run_ms,
            completion_threshold: None,
            allow_outside_workspace: false,
            journal_directory: JournalDirectory::Default,
            resume: None,
            on_event: None,
            authorize: None,
            verify: None,
        }
    }

    fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("maxTurns", self.max_turns),
            ("maxRequests", self.max_requests),
            (
                "maxGenerationSteps",
                u64::try_from(self.max_generation_steps).unwrap_or(u64::MAX),
            ),
            ("maxRunMs", self.max_run_ms),
        ] {
            if !(1..=2_147_483_647).contains(&value) {
                return Err(Error::failed(format!(
                    "{name} must be a positive integer <= 2147483647."
                )));
            }
        }
        for (name, value, max) in [
            ("gridBatchSize", self.grid_batch_size, 128),
            ("concurrency", self.concurrency, 16),
            ("searchWidth", self.search_width, 8),
        ] {
            if !(1..=max).contains(&value) {
                return Err(Error::failed(format!("{name} must be 1-{max}.")));
            }
        }
        if self
            .completion_threshold
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(Error::failed(
                "completionThreshold must be between 0 and 1.",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
struct Conversation {
    prompt: String,
    status: RunStatus,
    summary: String,
}

#[derive(Default)]
struct Session {
    running: bool,
    pending: Vec<String>,
    conversation: Vec<Conversation>,
    observations: Vec<ToolRecord>,
}

pub struct Harness {
    options: HarnessOptions,
    registry: IndexMap<String, Tool>,
    ast_registry: Arc<AstRegistry>,
    session: Mutex<Session>,
}

impl Harness {
    pub fn new(mut options: HarnessOptions) -> Result<Self> {
        options.validate()?;
        let ast_registry = AstRegistry::new(
            std::mem::take(&mut options.ast_adapters),
            options.bundled_asts,
        )?;
        let tools = options.tools.take().unwrap_or_else(tools::built_in_tools);
        let mut harness = Self {
            options,
            registry: IndexMap::new(),
            ast_registry: Arc::new(ast_registry),
            session: Mutex::new(Session::default()),
        };
        for tool in tools {
            harness.register_tool(tool)?;
        }
        Ok(harness)
    }

    pub fn register_tool(&mut self, tool: Tool) -> Result<()> {
        if self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running
        {
            return Err(Error::failed(
                "Register tools between runs, not during execution.",
            ));
        }
        if !TOOL_NAME.is_match(&tool.name) || matches!(tool.name.as_str(), "finish" | "blocked") {
            return Err(Error::failed(format!("Invalid tool name: {}", tool.name)));
        }
        if self.registry.contains_key(&tool.name) {
            return Err(Error::failed(format!("Duplicate tool: {}", tool.name)));
        }
        if tool.description.is_empty() {
            return Err(Error::failed(format!("Invalid tool: {}", tool.name)));
        }
        for (name, field) in &tool.fields {
            if !FIELD_NAME.is_match(name) || field.description.is_empty() {
                return Err(Error::failed(format!("Invalid field {}.{name}", tool.name)));
            }
            match &field.kind {
                FieldKind::Enum { choices } if !(2..=255).contains(&choices.len()) => {
                    return Err(Error::failed(format!("Invalid enum {}.{name}", tool.name)));
                }
                FieldKind::String {
                    max_bytes: Some(limit),
                    ..
                } if *limit == 0
                    || u64::try_from(*limit).is_ok_and(|value| value > 9_007_199_254_740_991) =>
                {
                    return Err(Error::failed(format!(
                        "Invalid size limit {}.{name}",
                        tool.name
                    )));
                }
                FieldKind::Number { min, max, default } => {
                    if min
                        .iter()
                        .chain(max)
                        .chain(default)
                        .any(|value| !value.is_finite())
                        || min.zip(*max).is_some_and(|(min, max)| min > max)
                        || default.is_some_and(|value| {
                            min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max)
                        })
                    {
                        return Err(Error::failed(format!(
                            "Invalid numeric bounds {}.{name}",
                            tool.name
                        )));
                    }
                }
                _ => {}
            }
        }
        if self.registry.len() >= 253 {
            return Err(Error::failed("At most 253 tools can be registered."));
        }
        self.registry.insert(tool.name.clone(), tool);
        Ok(())
    }

    pub fn register_ast(&mut self, adapter: AstAdapter) -> Result<()> {
        if self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running
        {
            return Err(Error::failed("Register AST adapters between runs."));
        }
        Arc::make_mut(&mut self.ast_registry).register(adapter)
    }

    pub fn enqueue(&self, instruction: impl Into<String>) -> Result<()> {
        let instruction = instruction.into();
        if instruction.trim().is_empty() {
            return Err(Error::failed("Instruction cannot be empty."));
        }
        if instruction.encode_utf16().count() > 32_000 {
            return Err(Error::failed("Instruction exceeds 32000 characters."));
        }
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .push(instruction);
        Ok(())
    }

    pub fn observe(&self, record: ToolRecord) -> Result<()> {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if session.running {
            return Err(Error::failed("Observe host commands between agent runs."));
        }
        session.observations.push(record);
        if session.observations.len() > 8 {
            session.observations.remove(0);
        }
        Ok(())
    }

    pub fn reset(&self) -> Result<()> {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if session.running {
            return Err(Error::failed(
                "Cancel the active run before clearing the session.",
            ));
        }
        *session = Session::default();
        Ok(())
    }

    pub async fn run(&self, prompt: &str, external_signal: Option<&Signal>) -> Result<RunResult> {
        if prompt.trim().is_empty() || prompt.encode_utf16().count() > 32_000 {
            return Err(Error::failed("Prompt must contain 1-32000 characters."));
        }
        {
            let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            if session.running {
                return Err(Error::failed("A harness instance supports one active run."));
            }
            session.running = true;
        }
        let guard = ActiveRun(self);
        let result = run::Run::new(self, prompt, external_signal)?
            .finish(prompt)
            .await;
        drop(guard);
        result
    }

    fn has_pending(&self) -> bool {
        !self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .is_empty()
    }

    async fn authorized(&self, tool: &Tool, args: &ToolArgs, signal: &Signal) -> Result<bool> {
        match &self.options.authorize {
            Some(authorize) => authorize(tool.clone(), args.clone(), signal.clone()).await,
            None => Ok(true),
        }
    }
}

struct ActiveRun<'a>(&'a Harness);

impl Drop for ActiveRun<'_> {
    fn drop(&mut self) {
        let mut session = self
            .0
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        session.pending.clear();
        session.running = false;
    }
}

fn trim(text: &str, size: usize) -> String {
    let length = text.encode_utf16().count();
    if length <= size {
        text.to_owned()
    } else {
        format!(
            "{}\n[{} characters omitted; read a targeted range for more]",
            decision_context::utf16_prefix(text, size),
            length - size
        )
    }
}

fn bounded_record(record: &ToolRecord, output_size: usize) -> ToolRecord {
    let mut record = record.clone();
    for value in record.args.values_mut() {
        if let Some(text) = value.as_str() {
            *value = serde_json::Value::String(trim(text, 3000));
        }
    }
    record.result.output = trim(&record.result.output, output_size);
    record
}
