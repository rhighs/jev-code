use std::fmt::Write;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use jev_sdk::{Error, Result, RunLimits, Signal};

use super::events::{self, Events};
use super::{Conversation, Harness, JournalDirectory};
use crate::decisions::Decisions;
use crate::run_context::RunContext;
use crate::timing;
use crate::types::{
    EndData, EventBody, Limits, ResumeInfo, RunResult, RunStatus, StartData, ToolContext,
    ToolOutputData, ToolRecord, TurnEndData, TurnTiming,
};
use crate::workspace;

pub(super) struct Run<'a> {
    pub harness: &'a Harness,
    pub events: Events,
    pub decisions: Decisions,
    pub context: ToolContext,
    pub messages: Vec<String>,
    pub records: Vec<ToolRecord>,
    pub plan: String,
    pub turn: u64,
    pub status: RunStatus,
    pub summary: String,
    pub model_summary: Option<String>,
    pub completion_rejections: usize,
    pub completion_size_failures: usize,
    pub verify_continuations: usize,
    pub action_size_failures: usize,
    pub repair_budget: super::repair::RepairBudget,
    started_at: String,
    timings: Vec<TurnTiming>,
    journal: Option<PathBuf>,
}

impl<'a> Run<'a> {
    pub fn new(harness: &'a Harness, prompt: &str, external: Option<&Signal>) -> Result<Self> {
        let started_at = timing::utc_now_rfc3339();
        let events = Events::new(harness.options.on_event.clone())?;
        let timeout = Signal::timeout(harness.options.max_run_ms);
        let signal = Signal::any(&[&timeout, external.unwrap_or(&Signal::never())]);
        let run_context = RunContext::new();
        let seed = harness.options.resume.as_ref();
        if let Some(seed) = seed {
            run_context.seed_decisions(&seed.decisions)?;
        }
        let decisions = Decisions::new(
            Arc::clone(&harness.options.provider),
            harness.options.max_requests,
            &signal,
            harness.options.concurrency,
            run_context.clone(),
            seed.map(|seed| RunLimits {
                decisions: seed.requests,
                ..RunLimits::default()
            }),
        );
        let sink = events.clone();
        let decisions = decisions.observe(Arc::new(move |data| {
            let sink = sink.clone();
            Box::pin(async move { sink.emit(EventBody::Decision(data)).await })
        }));
        let mut context = tool_context(harness, harness.options.workspace.clone(), signal);
        context.run_context = run_context;
        let budget = decisions.clone();
        context.assert_requests = Some(Arc::new(move |count| budget.assert_request_budget(count)));
        let output = events.clone();
        context.on_output = Some(Arc::new(move |stream, text| {
            let output = output.clone();
            Box::pin(async move {
                output
                    .emit(EventBody::ToolOutput(ToolOutputData { stream, text }))
                    .await
            })
        }));
        let retry = matches!(
            prompt
                .trim()
                .to_ascii_lowercase()
                .trim_end_matches(['.', '!']),
            "retry" | "try again"
        );
        let objective = if retry {
            harness
                .session
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .conversation
                .last()
                .map(|conversation| conversation.prompt.clone())
                .unwrap_or_else(|| prompt.to_owned())
        } else {
            prompt.to_owned()
        };
        Ok(Self {
            harness,
            events,
            decisions,
            context,
            messages: vec![objective],
            records: seed.map_or_else(Vec::new, |seed| seed.records.clone()),
            plan: seed.map_or_else(String::new, |seed| seed.plan.clone()),
            turn: 0,
            status: RunStatus::Limited,
            summary: "Turn budget exhausted; task was not reported complete.".to_owned(),
            model_summary: None,
            completion_rejections: 0,
            completion_size_failures: 0,
            verify_continuations: 0,
            action_size_failures: 0,
            repair_budget: super::repair::RepairBudget::default(),
            started_at,
            timings: Vec::new(),
            journal: None,
        })
    }

    async fn execute(&mut self, prompt: &str) -> Result<()> {
        self.decisions.throw_if_aborted()?;
        let workspace = tokio::fs::canonicalize(&self.harness.options.workspace).await?;
        let resolver = tool_context(self.harness, workspace.clone(), self.context.signal.clone());
        self.context.workspace = workspace.clone();
        self.context.resolve_path = resolver.resolve_path;
        let directory = match &self.harness.options.journal_directory {
            JournalDirectory::Default => Some(workspace.join(".jev/runs")),
            JournalDirectory::Disabled => None,
            JournalDirectory::Directory(directory) => Some(directory.clone()),
        };
        if let Some(directory) = directory {
            let path = directory.join(format!("{}.jsonl", self.events.id));
            self.events.open(path.clone()).await?;
            self.journal = Some(path);
        }
        let seed = self.harness.options.resume.as_ref();
        self.events
            .emit(EventBody::Start(StartData {
                schema: 1,
                prompt: prompt.to_owned(),
                workspace: workspace.to_string_lossy().into_owned(),
                decoder: "dynamic".to_owned(),
                limits: Limits {
                    turns: self.harness.options.max_turns,
                    requests: self.harness.options.max_requests,
                },
                journal: self
                    .journal
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                resume: seed.map(|seed| ResumeInfo {
                    from: seed.from.clone(),
                    turns: seed.turns,
                    requests: seed.requests,
                }),
            }))
            .await?;
        if self.resume_exhausted() {
            if let Some(seed) = seed {
                self.summary = format!(
                    "Run {} carried {} turn{} and must continue at turn {}, but the configured turn budget is {}; pass --max-turns {} or higher to resume it.",
                    seed.from,
                    seed.turns,
                    if seed.turns == 1 { "" } else { "s" },
                    seed.turn,
                    self.harness.options.max_turns,
                    seed.turn
                );
                self.turn = seed.turns;
            }
            return Ok(());
        }
        for turn in seed.map_or(1, |seed| seed.turn)..=self.harness.options.max_turns {
            self.turn = turn;
            self.events.set_turn(turn);
            let started = Instant::now();
            let requests = self.decisions.requests();
            let outcome = self.single_turn().await;
            let timing = TurnTiming {
                turn,
                duration_ms: events::millis(started),
                elapsed_ms: self.events.elapsed_ms(),
                requests: self.decisions.requests().saturating_sub(requests),
            };
            self.timings.push(timing.clone());
            self.events
                .emit(EventBody::TurnEnd(TurnEndData {
                    duration_ms: timing.duration_ms,
                    elapsed_ms: timing.elapsed_ms,
                    requests: timing.requests,
                }))
                .await?;
            if outcome? {
                break;
            }
        }
        Ok(())
    }

    pub async fn finish(mut self, prompt: &str) -> Result<RunResult> {
        if let Err(error) = self.execute(prompt).await {
            self.status = if self.context.signal.deadline_exceeded().is_some() || error.is_limit() {
                RunStatus::Limited
            } else if self.context.signal.aborted() {
                RunStatus::Cancelled
            } else {
                RunStatus::Error
            };
            self.summary = if self.context.signal.deadline_exceeded().is_some() {
                "Run time budget exhausted.".to_owned()
            } else if self.context.signal.aborted() {
                self.context
                    .signal
                    .reason()
                    .unwrap_or_else(|| error.to_string())
            } else {
                error.to_string()
            };
        }
        if self.status != RunStatus::Completed && self.journal.is_some() && !self.resume_exhausted()
        {
            let _ = write!(
                self.summary,
                "\nResume this run with jev-code --resume {}.",
                self.events.id
            );
        }
        let result = RunResult {
            id: self.events.id.clone(),
            started_at: self.started_at.clone(),
            ended_at: timing::utc_now_rfc3339(),
            duration_ms: self.events.elapsed_ms(),
            turn_timings: self.timings.clone(),
            status: self.status,
            summary: self.summary.clone(),
            model_summary: self.model_summary.clone(),
            turns: self.turn,
            requests: self.decisions.requests(),
            usage: self.decisions.usage(),
            records: self.records.clone(),
        };
        {
            let mut session = self
                .harness
                .session
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            session.conversation.push(Conversation {
                prompt: super::trim(&self.messages.join("\nUpdate: "), 3000),
                status: result.status,
                summary: super::trim(&result.summary, 2000),
            });
            if session.conversation.len() > 4 {
                session.conversation.remove(0);
            }
        }
        self.events.set_turn(self.turn);
        self.events
            .emit(EventBody::End(EndData {
                status: result.status,
                summary: result.summary.clone(),
                model_summary: result.model_summary.clone(),
                turns: result.turns,
                requests: result.requests,
                usage: result.usage,
                started_at: result.started_at.clone().into(),
                ended_at: result.ended_at.clone().into(),
                duration_ms: result.duration_ms,
            }))
            .await?;
        Ok(result)
    }

    fn resume_exhausted(&self) -> bool {
        self.harness
            .options
            .resume
            .as_ref()
            .is_some_and(|seed| seed.turn > self.harness.options.max_turns)
    }

    pub async fn fail(
        &mut self,
        action: &str,
        args: crate::types::ToolArgs,
        output: impl Into<String>,
    ) -> Result<()> {
        let record = ToolRecord {
            turn: self.turn,
            tool: action.to_owned(),
            args,
            result: crate::types::ToolResult::fail(output),
            repair: None,
        };
        self.records.push(record.clone());
        self.events.emit(EventBody::ToolEnd(record)).await
    }

    pub async fn input(&self, instruction: String) -> Result<()> {
        self.events
            .emit(EventBody::Input(crate::types::InputData { instruction }))
            .await
    }

    pub fn fatal(&self, error: &Error) -> bool {
        self.context.signal.aborted()
            || error.is_decision()
            || (error.is_limit() && self.decisions.exhausted())
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.context.run_context.dispose();
    }
}

fn tool_context(harness: &Harness, workspace: PathBuf, signal: Signal) -> ToolContext {
    let root = workspace.clone();
    let outside = harness.options.allow_outside_workspace;
    ToolContext::new(
        workspace,
        signal,
        Arc::new(move |path| workspace::resolve_workspace_path(&root, path, outside)),
    )
}
