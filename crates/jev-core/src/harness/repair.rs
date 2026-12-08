use std::collections::HashSet;

use indexmap::IndexMap;
use jev_sdk::Result;
use serde_json::json;

use super::Verification;
use super::run::Run;
use crate::generation::GenerateOptions;
use crate::python_generation::{self, RepairOutcome, RepairedPython};
use crate::python_units::{self, FailureAttribution};
use crate::run_context::{DecisionSnapshot, LineMap, RunContext, RunStateSnapshot};
use crate::types::{
    EventBody, FieldKind, Tool, ToolArgs, ToolRecord, ToolRepairRecord, ToolStartData,
};

struct RepairSnapshot {
    context: RunContext,
    files: Vec<(String, Option<String>, Option<LineMap>)>,
    decisions: Vec<DecisionSnapshot>,
    state: Option<RunStateSnapshot>,
}

impl Drop for RepairSnapshot {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            for (path, source, lines) in self.files.drain(..) {
                let _ = self.context.restore_file(&path, source, lines);
            }
            let _ = self.context.restore_run_state(state);
            let _ = self.context.restore_decisions(&self.decisions);
        }
    }
}

struct PreparedRepair {
    repaired: RepairedPython,
    snapshot: RepairSnapshot,
}

enum RepairBuild {
    Prepared(Box<PreparedRepair>),
    Failed(String),
    Unavailable,
}

#[derive(Default)]
pub(super) struct RepairBudget {
    cycles: IndexMap<String, u64>,
    unattributed: HashSet<String>,
}

impl Run<'_> {
    pub(super) async fn repair_runtime_failure(
        &mut self,
        mut record: ToolRecord,
        tool: &Tool,
        options: &GenerateOptions,
    ) -> Result<ToolRecord> {
        for cycle in 0..2 {
            let Some(attribution) = self.attribution(&record.result.output)? else {
                let key =
                    crate::decision_context::utf16_prefix(&record.result.output, 160).to_owned();
                if cycle == 0
                    && record
                        .result
                        .output
                        .contains("Traceback (most recent call last)")
                    && self.repair_budget.unattributed.insert(key)
                {
                    self.repair_note("the Python traceback could not be attributed to a generated decision; fix the failure directly.").await?;
                }
                return Ok(record);
            };
            if !self.take_repair_cycle(&attribution.target) {
                self.repair_note(format!("Repair budget exhausted for {} after 2 cycles; the failure must be fixed directly.", attribution.target)).await?;
                return Ok(record);
            }
            let repair = match self.build_repair(&attribution, options).await? {
                RepairBuild::Prepared(repair) => repair,
                RepairBuild::Failed(reason) => {
                    self.repair_note(format!(
                        "Runtime repair for {} failed: {reason}; fix the failure directly.",
                        attribution.target
                    ))
                    .await?;
                    return Ok(record);
                }
                RepairBuild::Unavailable => {
                    self.repair_note(format!("Runtime repair for {} found no usable decision path; fix the failure directly.", attribution.target)).await?;
                    return Ok(record);
                }
            };
            let outcome = repair.repaired.outcome.clone();
            if !self.write_repaired(*repair, &attribution).await? {
                self.repair_note(format!("The repair write for {} was declined or failed; the file was left unchanged and the failure stands.", attribution.target)).await?;
                return Ok(record);
            }
            if !self
                .harness
                .authorized(tool, &record.args, &self.context.signal)
                .await?
            {
                self.repair_note(format!(
                    "The repaired shell retry for {} was declined; the failure stands.",
                    attribution.target
                ))
                .await?;
                return Ok(record);
            }
            self.decisions.throw_if_aborted()?;
            self.events
                .emit(EventBody::ToolStart(ToolStartData {
                    tool: record.tool.clone(),
                    args: record.args.clone(),
                }))
                .await?;
            let result = tool.execute(&record.args, &self.context).await?;
            record = ToolRecord {
                turn: self.turn,
                tool: record.tool,
                args: record.args,
                result,
                repair: Some(repair_record(
                    &outcome,
                    &attribution.target,
                    Some(cycle + 1),
                )),
            };
            self.events.emit(EventBody::ToolEnd(record.clone())).await?;
            if record.result.ok {
                self.repair_budget.cycles.shift_remove(&attribution.target);
                return Ok(record);
            }
        }
        if let Some(attribution) = self.attribution(&record.result.output)? {
            self.repair_note(format!("Repair budget exhausted for {} after 2 cycles; the failure must be fixed directly.", attribution.target)).await?;
        }
        Ok(record)
    }

    pub(super) async fn verify_run(&mut self, options: &GenerateOptions) -> Result<Verification> {
        let mut result = self.verification().await?;
        for _ in 0..2 {
            if result.ok {
                break;
            }
            let Some(attribution) = self.attribution(&result.reason)? else {
                break;
            };
            if !self.take_repair_cycle(&attribution.target) {
                break;
            }
            let repair = match self.build_repair(&attribution, options).await? {
                RepairBuild::Prepared(repair) => repair,
                RepairBuild::Failed(reason) => {
                    self.input(format!("Repair note: runtime repair for {} failed: {reason}; the verification failure stands.", attribution.target)).await?;
                    break;
                }
                RepairBuild::Unavailable => break,
            };
            if !self.write_repaired(*repair, &attribution).await? {
                break;
            }
            result = self.verification().await?;
            if result.ok {
                self.repair_budget.cycles.shift_remove(&attribution.target);
            }
        }
        Ok(result)
    }

    async fn verification(&self) -> Result<Verification> {
        let Some(verify) = &self.harness.options.verify else {
            return Ok(Verification {
                ok: true,
                reason: String::new(),
            });
        };
        self.decisions
            .resources()
            .race(async {
                Ok(verify(self.context.workspace.clone())
                    .await
                    .unwrap_or_else(|error| Verification {
                        ok: false,
                        reason: format!("verifier threw: {error}"),
                    }))
            })
            .await
    }

    fn take_repair_cycle(&mut self, target: &str) -> bool {
        let used = self
            .repair_budget
            .cycles
            .entry(target.to_owned())
            .or_default();
        if *used >= 2 {
            return false;
        }
        *used += 1;
        true
    }

    fn attribution(&self, output: &str) -> Result<Option<FailureAttribution>> {
        python_units::attribute_failure(
            &self.context.run_context,
            output,
            &self.context.workspace.to_string_lossy(),
        )
    }

    async fn repair_note(&mut self, message: impl Into<String>) -> Result<()> {
        let instruction = format!("Repair note: {}", message.into());
        self.messages.push(instruction.clone());
        self.input(instruction).await
    }

    fn repair_options(&self, field: &str, base: &GenerateOptions) -> GenerateOptions {
        let spec = self
            .harness
            .registry
            .values()
            .find_map(|tool| tool.fields.get(field));
        let (max_bytes, allow_empty) = match spec.map(|spec| &spec.kind) {
            Some(FieldKind::String {
                max_bytes,
                allow_empty,
                ..
            }) => (max_bytes.unwrap_or(256_000), allow_empty.unwrap_or(false)),
            _ => (256_000, false),
        };
        GenerateOptions {
            max_bytes,
            allow_empty,
            ..base.clone()
        }
    }

    async fn build_repair(
        &self,
        attribution: &FailureAttribution,
        options: &GenerateOptions,
    ) -> Result<RepairBuild> {
        let context = &self.context.run_context;
        let mut files = vec![attribution.path.clone()];
        for path in context.line_paths()? {
            if context
                .lines_for(&path)?
                .and_then(|lines| lines.first().map(|(_, slot)| slot.target.clone()))
                .flatten()
                .as_deref()
                == Some(&attribution.target)
                && !files.contains(&path)
            {
                files.push(path);
            }
        }
        for path in &files {
            if let Some(expected) = context.source_for(path)? {
                let current = tokio::fs::read_to_string(self.context.workspace.join(path))
                    .await
                    .ok();
                if current.as_deref() != Some(&expected) {
                    return Ok(RepairBuild::Unavailable);
                }
            }
        }
        let snapshot = RepairSnapshot {
            context: context.clone(),
            files: files
                .into_iter()
                .map(|path| {
                    Ok((
                        path.clone(),
                        context.source_for(&path)?,
                        context.lines_for(&path)?,
                    ))
                })
                .collect::<Result<_>>()?,
            decisions: context.snapshot_decisions()?,
            state: Some(context.snapshot_run_state()?),
        };
        match python_generation::repair_python_failure(
            &self.decisions,
            context,
            attribution,
            &self.repair_options(&attribution.field, options),
        )
        .await
        {
            Ok(Some(repaired)) => Ok(RepairBuild::Prepared(Box::new(PreparedRepair {
                repaired,
                snapshot,
            }))),
            Ok(None) => Ok(RepairBuild::Unavailable),
            Err(error) if self.context.signal.aborted() => Err(error),
            Err(error) => Ok(RepairBuild::Failed(error.to_string())),
        }
    }

    async fn write_repaired(
        &self,
        mut repair: PreparedRepair,
        attribution: &FailureAttribution,
    ) -> Result<bool> {
        if repair.repaired.files.is_empty() {
            return Ok(false);
        }
        let multiple = repair.repaired.files.len() > 1;
        let Some(tool) = self.harness.registry.get(if multiple {
            "write_files"
        } else {
            "write_file"
        }) else {
            return Ok(false);
        };
        let args = if multiple {
            ToolArgs::from_iter([(
                "files".to_owned(),
                json!(serde_json::to_string(&repair.repaired.files)?),
            )])
        } else {
            let Some((path, content)) = repair.repaired.files.first() else {
                return Ok(false);
            };
            ToolArgs::from_iter([
                ("path".to_owned(), json!(path)),
                ("content".to_owned(), json!(content)),
            ])
        };
        if !self
            .harness
            .authorized(tool, &args, &self.context.signal)
            .await?
        {
            return Ok(false);
        }
        self.decisions.throw_if_aborted()?;
        self.events
            .emit(EventBody::ToolStart(ToolStartData {
                tool: tool.name.clone(),
                args: args.clone(),
            }))
            .await?;
        let result = tool.execute(&args, &self.context).await?;
        let record = ToolRecord {
            turn: self.turn,
            tool: tool.name.clone(),
            args,
            result,
            repair: Some(repair_record(
                &repair.repaired.outcome,
                &attribution.target,
                None,
            )),
        };
        self.events.emit(EventBody::ToolEnd(record.clone())).await?;
        if !record.result.ok {
            return Ok(false);
        }
        if tool.name == "write_file"
            && let Some((field, _)) = tool.fields.iter().find(|(name, spec)| {
                name.as_str() != "path" && matches!(spec.kind, FieldKind::String { .. })
            })
            && let Some(path) = record.args.get("path").and_then(serde_json::Value::as_str)
        {
            self.context.run_context.adopt_written_file(field, path)?;
        }
        repair.snapshot.state = None;
        Ok(true)
    }
}

fn repair_record(outcome: &RepairOutcome, target: &str, cycle: Option<u64>) -> ToolRepairRecord {
    ToolRepairRecord {
        kind: outcome.kind,
        target: target.to_owned(),
        decision_id: outcome.decision_id,
        forced: outcome.forced.clone(),
        notes: (!outcome.notes.is_empty()).then(|| outcome.notes.clone()),
        cycle,
    }
}
