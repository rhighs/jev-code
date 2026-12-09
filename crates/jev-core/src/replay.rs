use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::decisions::DecisionAlternative;
use crate::error::{Error, Result};
use crate::harness::ResumeSeed;
use crate::print::Printer;
use crate::run_context::{self, DecisionSeed};
use crate::signal::Signal;
use crate::types::{EventBody, HarnessEvent, RunStatus, ToolEffect, ToolRecord, ToolResult};

pub const SCHEMA: u64 = 1;
pub const MAX_GAP_MS: u64 = 2000;

pub async fn find_journal(cwd: &Path, run_id: &str) -> Result<Option<PathBuf>> {
    if run_id.ends_with(".jsonl") {
        let path = std::path::absolute(cwd.join(run_id))?;
        return Ok(tokio::fs::try_exists(&path).await?.then_some(path));
    }
    let direct = cwd.join(".jev/runs").join(format!("{run_id}.jsonl"));
    if tokio::fs::try_exists(&direct).await? {
        return Ok(Some(direct));
    }
    let Ok(mut tasks) = tokio::fs::read_dir(cwd.join(".jev/eval/journals")).await else {
        return Ok(None);
    };
    while let Some(task) = tasks.next_entry().await? {
        let path = task.path().join(format!("{run_id}.jsonl"));
        if tokio::fs::try_exists(&path).await? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub async fn read_journal(path: &Path) -> Result<Vec<HarnessEvent>> {
    tokio::fs::read_to_string(path)
        .await?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(Error::from))
        .collect()
}

pub fn check_schema(events: &[HarnessEvent]) -> Result<Option<String>> {
    let Some(HarnessEvent {
        body: EventBody::Start(start),
        ..
    }) = events.first()
    else {
        return Err(Error::failed("Journal does not begin with a start event."));
    };
    if start.schema > SCHEMA {
        return Err(Error::failed(format!(
            "Journal schema {} is newer than the supported schema {SCHEMA}.",
            start.schema
        )));
    }
    Ok((start.schema < SCHEMA).then(|| {
        format!(
            "journal schema {} predates schema {SCHEMA}; replaying best-effort.",
            start.schema
        )
    }))
}

#[must_use]
pub fn gap_ms(prev: &HarnessEvent, current: &HarnessEvent, speed: f64) -> f64 {
    if speed > 0.0 {
        ((current.elapsed_ms.saturating_sub(prev.elapsed_ms)) as f64 / speed).min(MAX_GAP_MS as f64)
    } else {
        0.0
    }
}

pub async fn drive(
    events: &[HarnessEvent],
    speed: f64,
    mut emit: impl FnMut(&HarnessEvent) -> Result<()> + Send,
    signal: &Signal,
) -> Result<()> {
    let mut previous = None;
    for event in events {
        if signal.aborted() {
            return Ok(());
        }
        if let Some(previous) = previous {
            let wait = gap_ms(previous, event, speed);
            if wait > 0.0 {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs_f64(wait / 1000.0)) => {},
                    () = signal.cancelled() => return Ok(()),
                }
            }
        }
        if signal.aborted() {
            return Ok(());
        }
        emit(event)?;
        previous = Some(event);
    }
    Ok(())
}

pub async fn replay_plain(
    events: &[HarnessEvent],
    stdout: &mut (dyn Write + Send),
    stderr: Box<dyn Write + Send>,
    stderr_is_tty: bool,
    speed: f64,
    signal: &Signal,
) -> Result<()> {
    let mut printer = Printer::new(stderr, None, stderr_is_tty);
    drive(events, speed, |event| printer.on_event(event), signal).await?;
    if !signal.aborted() {
        let summary = printer.summary();
        if !summary.is_empty() {
            writeln!(stdout, "{}", summary.join("\n"))?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ResumePlan {
    pub from: String,
    pub prompt: String,
    pub workspace: PathBuf,
    pub turn: u64,
    pub turns: u64,
    pub requests: u64,
    pub records: Vec<ToolRecord>,
    pub plan: String,
    pub decisions: Vec<DecisionSeed>,
    pub warnings: Vec<String>,
}

impl ResumePlan {
    #[must_use]
    pub fn seed(&self) -> ResumeSeed {
        ResumeSeed {
            from: self.from.clone(),
            turn: self.turn,
            turns: self.turns,
            requests: self.requests,
            records: self.records.clone(),
            plan: self.plan.clone(),
            decisions: self.decisions.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResumableJournal {
    pub all: Vec<HarnessEvent>,
    pub events: Vec<HarnessEvent>,
    pub truncated: usize,
    pub torn: bool,
}

pub async fn read_resumable_journal(path: &Path) -> Result<ResumableJournal> {
    let text = tokio::fs::read_to_string(path).await?;
    let lines: Vec<_> = text.lines().collect();
    let mut all = Vec::new();
    let mut torn = false;
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value = match serde_json::from_str::<serde_json::Value>(line) {
            Ok(value) => value,
            Err(error)
                if lines[index + 1..]
                    .iter()
                    .any(|line| !line.trim().is_empty()) =>
            {
                return Err(error.into());
            }
            Err(_) => {
                torn = true;
                break;
            }
        };
        all.push(serde_json::from_value::<HarnessEvent>(value)?);
    }
    let cut = all
        .iter()
        .rposition(|event| matches!(event.body, EventBody::TurnEnd(_)))
        .map(|index| index + 1)
        .unwrap_or_else(|| {
            all.iter()
                .position(|event| matches!(event.body, EventBody::Turn(_)))
                .map_or(all.len(), |index| index.max(1))
        });
    Ok(ResumableJournal {
        events: all[..cut].to_vec(),
        truncated: all.len() - cut,
        all,
        torn,
    })
}

pub async fn find_latest_journal(cwd: &Path) -> Result<Option<PathBuf>> {
    let Ok(mut entries) = tokio::fs::read_dir(cwd.join(".jev/runs")).await else {
        return Ok(None);
    };
    let mut best = None;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "jsonl")
        {
            continue;
        }
        let Ok(metadata) = tokio::fs::metadata(&path).await else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let candidate = (metadata.modified()?, path);
        if best.as_ref().is_none_or(|best| candidate > *best) {
            best = Some(candidate);
        }
    }
    Ok(best.map(|(_, path)| path))
}

pub type EffectLookup = Box<dyn Fn(&str) -> Option<ToolEffect> + Send + Sync>;

pub struct ResumeOptions {
    pub journal_path: PathBuf,
    pub workspace: PathBuf,
    pub effect_of: EffectLookup,
}

pub async fn prepare_resume(options: ResumeOptions) -> Result<ResumePlan> {
    let path = std::path::absolute(&options.journal_path)?;
    if path.to_string_lossy().contains("/.jev/eval/journals/") {
        return Err(Error::failed(format!(
            "Journal {} belongs to an eval run, whose workspace is a temporary directory; eval journals cannot be resumed.",
            path.display()
        )));
    }
    let read = read_resumable_journal(&path).await?;
    check_schema(&read.events)?;
    let Some(HarnessEvent {
        body: EventBody::Start(start),
        run_id,
        ..
    }) = read.events.first()
    else {
        return Err(Error::failed(format!(
            "Journal {} does not begin with a start event.",
            path.display()
        )));
    };
    if read.all.iter().any(
        |event| matches!(&event.body, EventBody::End(end) if end.status == RunStatus::Completed),
    ) {
        return Err(Error::failed(format!(
            "Run {run_id} already completed; there is nothing to resume."
        )));
    }
    let workspace = tokio::fs::canonicalize(&options.workspace)
        .await
        .map_err(|_| {
            Error::failed(format!(
                "Workspace {} does not exist.",
                options.workspace.display()
            ))
        })?;
    if start.workspace != workspace.to_string_lossy() {
        return Err(Error::failed(format!(
            "Run {run_id} belongs to workspace {}; pass --workspace {} to resume it.",
            start.workspace, start.workspace
        )));
    }

    let mut warnings = Vec::new();
    if read.torn {
        warnings.push("the journal's final line was incomplete and was ignored".to_owned());
    }
    if read.truncated > 0 {
        warnings.push(format!(
            "ignored {} journal event{} after the last complete turn_end",
            read.truncated,
            if read.truncated == 1 { "" } else { "s" }
        ));
    }
    let mut pending = Vec::new();
    for (index, event) in read.events.iter().enumerate() {
        match event.body {
            EventBody::ToolStart(_) => pending.push(index),
            EventBody::ToolEnd(_) => {
                pending.pop();
            }
            _ => {}
        }
    }
    let mut result = ResumePlan {
        from: run_id.clone(),
        prompt: start.prompt.clone(),
        workspace,
        turn: 1,
        turns: 0,
        requests: start.resume.as_ref().map_or(0, |resume| resume.requests),
        records: Vec::new(),
        plan: String::new(),
        decisions: Vec::new(),
        warnings,
    };
    for (index, event) in read.events.iter().enumerate() {
        match &event.body {
            EventBody::Turn(data) => result.plan.clone_from(&data.plan),
            EventBody::TurnEnd(data) => {
                result.requests = result
                    .requests
                    .checked_add(data.requests)
                    .ok_or_else(|| Error::failed("Journal request count overflow."))?;
                result.turn = event
                    .turn
                    .checked_add(1)
                    .ok_or_else(|| Error::failed("Journal turn count overflow."))?;
                result.turns = event.turn;
            }
            EventBody::ToolEnd(record) => result.records.push(record.clone()),
            EventBody::ToolStart(data) if pending.contains(&index) => {
                if matches!(
                    (options.effect_of)(&data.tool),
                    None | Some(ToolEffect::Shell)
                ) {
                    return Err(Error::failed(format!(
                        "Run {run_id} was interrupted while {} {} was in flight; its effect cannot be verified, so resume refuses to continue. Run the command again to confirm its outcome.",
                        data.tool,
                        serde_json::to_string(&data.args)?
                    )));
                }
                result.warnings.push(format!("the {} call at turn {} has no journaled result; its outcome is recorded as unknown and is not replayed", data.tool, event.turn));
                result.records.push(ToolRecord {
                    turn: event.turn,
                    tool: data.tool.clone(),
                    args: data.args.clone(),
                    result: ToolResult::fail("Unknown outcome: the run was interrupted while this tool call was in flight; resume did not replay it."),
                    repair: None,
                });
            }
            EventBody::Decision(data) => {
                if let (Some(decision_id), Some(choice), Some(alternatives), Some(field)) = (
                    data.decision_id,
                    &data.choice,
                    &data.options,
                    &data.identity.field,
                ) {
                    result.decisions.push(DecisionSeed {
                        decision_id,
                        scope: run_context::attempt_scope(
                            field,
                            data.identity.unit.as_deref(),
                            data.identity.candidate,
                            None,
                        ),
                        question_key: data.identity.slot.clone().unwrap_or_else(|| field.clone()),
                        identity: data.identity.clone(),
                        chosen: choice.clone(),
                        alternatives: alternatives
                            .iter()
                            .map(|option| DecisionAlternative {
                                label: option.label.clone(),
                                probability: option.probability,
                            })
                            .collect(),
                        near_tie: data.near_tie.unwrap_or(false),
                        kind: None,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(result)
}
