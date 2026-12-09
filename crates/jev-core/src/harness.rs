use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde::Serialize;

use crate::ast_adapters::AstRegistry;
use crate::client::DecisionProvider;
use crate::decision_context;
use crate::error::{Error, Result};
use crate::run_context::DecisionSeed;
use crate::signal::Signal;
use crate::tools;
use crate::types::{HarnessEvent, RunResult, RunStatus, Tool, ToolArgs, ToolRecord};

mod events;
mod repair;
mod run;
mod turn;

#[cfg(test)]
mod repair_tests;
#[cfg(test)]
mod tests;

pub const DEFAULT_LIMITS: HarnessLimits = HarnessLimits {
    max_turns: 50,
    max_requests: 512,
    max_generation_steps: 256,
    max_run_ms: 300_000,
};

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
    pub experimental_grid: bool,
    pub max_turns: u64,
    pub max_requests: u64,
    pub max_generation_steps: usize,
    pub grid_batch_size: usize,
    pub concurrency: usize,
    pub search_width: usize,
    pub max_run_ms: u64,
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
            experimental_grid: false,
            max_turns: DEFAULT_LIMITS.max_turns,
            max_requests: DEFAULT_LIMITS.max_requests,
            max_generation_steps: DEFAULT_LIMITS.max_generation_steps,
            grid_batch_size: 8,
            concurrency: 4,
            search_width: 1,
            max_run_ms: DEFAULT_LIMITS.max_run_ms,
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
    pub fn new(options: HarnessOptions) -> Result<Self> {
        options.validate()?;
        let registry = tools::built_in_tools()
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
        Ok(Self {
            options,
            registry,
            ast_registry: Arc::new(AstRegistry::default()),
            session: Mutex::new(Session::default()),
        })
    }

    #[cfg(test)]
    pub(super) fn with_tools(options: HarnessOptions, tools: Vec<Tool>) -> Result<Self> {
        let mut harness = Self::new(options)?;
        harness.registry = tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
        Ok(harness)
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
