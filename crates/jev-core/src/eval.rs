use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use jev_sdk::{DecisionProvider, Error, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::process::Command;

use crate::env;
use crate::harness::{EventHook, Harness, HarnessOptions, JournalDirectory, Verification};
use crate::timing;
use crate::tools;
use crate::types::RunStatus;

mod checkers;
mod python;

pub use python::{RunPythonOptions, RunPythonResult, run_python};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub ok: bool,
    pub reason: String,
}

pub type Checker = Arc<dyn Fn(PathBuf) -> BoxFuture<'static, Result<CheckResult>> + Send + Sync>;
pub type RecordHook = Arc<dyn Fn(&EvalRecord) + Send + Sync>;

fn deserialize_u64_limit<'de, D: Deserializer<'de>>(
    deserializer: D,
    field: &str,
) -> std::result::Result<Option<u64>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    value
        .as_f64()
        .filter(|limit| {
            limit.is_finite()
                && limit.fract() == 0.0
                && *limit >= 1.0
                && *limit <= 9_007_199_254_740_991.0
        })
        .map(|limit| Some(limit as u64))
        .ok_or_else(|| {
            serde::de::Error::custom(format!("limit {field} must be a positive integer."))
        })
}

fn deserialize_max_turns<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    deserialize_u64_limit(deserializer, "maxTurns")
}

fn deserialize_max_requests<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    deserialize_u64_limit(deserializer, "maxRequests")
}

fn deserialize_max_generation_steps<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<usize>, D::Error> {
    deserialize_u64_limit(deserializer, "maxGenerationSteps")?
        .map(|limit| usize::try_from(limit).map_err(serde::de::Error::custom))
        .transpose()
}

fn deserialize_max_run_ms<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    deserialize_u64_limit(deserializer, "maxRunMs")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskLimits {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_max_turns"
    )]
    pub max_turns: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_max_requests"
    )]
    pub max_requests: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_max_generation_steps"
    )]
    pub max_generation_steps: Option<usize>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_max_run_ms"
    )]
    pub max_run_ms: Option<u64>,
}

#[derive(Clone)]
pub struct EvalTask {
    pub name: String,
    pub dir: PathBuf,
    pub prompt: String,
    pub stage: String,
    pub limits: TaskLimits,
    pub check: Checker,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalRecord {
    pub task: String,
    pub stage: String,
    pub status: RunStatus,
    pub summary: String,
    pub check: CheckResult,
    pub turns: u64,
    pub requests: u64,
    pub input_tokens: u64,
    pub duration_ms: u64,
    pub run_id: String,
    pub commit: Option<String>,
    pub started_at: String,
    pub search_width: usize,
}

#[must_use]
pub fn default_tasks_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval")
}

pub async fn load_task(dir: &Path, checker: Option<Checker>) -> Result<EvalTask> {
    let raw: Value =
        serde_json::from_str(&tokio::fs::read_to_string(dir.join("task.json")).await?)?;
    let prompt = raw["prompt"]
        .as_str()
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| Error::failed(format!("{}: task.json needs a prompt.", dir.display())))?;
    let stage = raw["stage"]
        .as_str()
        .filter(|stage| !stage.is_empty())
        .ok_or_else(|| Error::failed(format!("{}: task.json needs a stage.", dir.display())))?;
    let limits = match raw.get("limits").filter(|value| !value.is_null()) {
        Some(value) if !value.is_object() => {
            return Err(Error::failed(format!(
                "{}: limits must be an object.",
                dir.display()
            )));
        }
        Some(value) => serde_json::from_value::<TaskLimits>(value.clone()).map_err(|error| {
            let detail = error.to_string();
            let message = if let Some(key) = detail
                .strip_prefix("unknown field `")
                .and_then(|rest| rest.split('`').next())
            {
                format!("unknown limit {key}.")
            } else {
                detail
            };
            Error::failed(format!("{}: {message}", dir.display()))
        })?,
        None => TaskLimits::default(),
    };
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::failed("Task directory needs a UTF-8 name."))?
        .to_owned();
    let check = match checker {
        Some(checker) => checker,
        None => checkers::built_in(&name, &raw)?.ok_or_else(|| {
            Error::failed(format!(
                "No built-in checker for eval task {name}; provide a Checker callback."
            ))
        })?,
    };
    Ok(EvalTask {
        name,
        dir: dir.to_path_buf(),
        prompt: prompt.to_owned(),
        stage: stage.to_owned(),
        limits,
        check,
    })
}

pub async fn load_tasks(
    tasks_dir: &Path,
    only: Option<&str>,
    checker: Option<Checker>,
) -> Result<Vec<EvalTask>> {
    let mut entries = tokio::fs::read_dir(tasks_dir).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Error::failed(format!(
                "Eval tasks directory {} was not found. Eval runs from a jev-code source checkout (`cargo run -p jev-code -- eval`).",
                tasks_dir.display()
            ))
        } else {
            error.into()
        }
    })?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            names.push(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| Error::failed("Task directory needs a UTF-8 name."))?,
            );
        }
    }
    names.sort();
    if let Some(only) = only
        && !names.iter().any(|name| name == only)
    {
        return Err(Error::failed(format!(
            "Unknown eval task: {only}. Available: {}.",
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        )));
    }
    let mut tasks = Vec::new();
    for name in names
        .into_iter()
        .filter(|name| only.is_none_or(|only| only == name))
    {
        tasks.push(load_task(&tasks_dir.join(name), checker.clone()).await?);
    }
    Ok(tasks)
}

pub struct RunEvalOptions {
    pub provider: Arc<dyn DecisionProvider>,
    pub out: PathBuf,
    pub tasks_dir: PathBuf,
    pub only: Option<String>,
    pub checker: Option<Checker>,
    pub on_event: Option<EventHook>,
    pub on_record: Option<RecordHook>,
    pub search_width: usize,
}

impl RunEvalOptions {
    #[must_use]
    pub fn new(provider: Arc<dyn DecisionProvider>, out: impl Into<PathBuf>) -> Self {
        Self {
            provider,
            out: out.into(),
            tasks_dir: default_tasks_dir(),
            only: None,
            checker: None,
            on_event: None,
            on_record: None,
            search_width: 1,
        }
    }
}

pub async fn run_eval(opts: RunEvalOptions) -> Result<Vec<EvalRecord>> {
    let tasks = load_tasks(&opts.tasks_dir, opts.only.as_deref(), opts.checker).await?;
    let mut command = Command::new("git");
    env::sanitize_command(&mut command);
    let commit = command
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    let dir = std::path::absolute(&opts.out)?.join(".jev/eval");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let file = dir.join(format!(
        "{}.json",
        timing::utc_now_rfc3339().replace([':', '.'], "-")
    ));
    let mut records = Vec::new();
    for task in tasks {
        let workspace = tempfile::Builder::new()
            .prefix(&format!("jev-eval-{}-", task.name))
            .tempdir()?;
        let mut harness = HarnessOptions::new(workspace.path(), Arc::clone(&opts.provider));
        harness.tools = Some(tools::built_in_tools());
        harness.journal_directory =
            JournalDirectory::Directory(dir.join("journals").join(&task.name));
        if let Some(limit) = task.limits.max_turns {
            harness.max_turns = limit;
        }
        if let Some(limit) = task.limits.max_requests {
            harness.max_requests = limit;
        }
        if let Some(limit) = task.limits.max_generation_steps {
            harness.max_generation_steps = limit;
        }
        if let Some(limit) = task.limits.max_run_ms {
            harness.max_run_ms = limit;
        }
        harness.authorize = Some(Arc::new(|_, _, _| Box::pin(async { Ok(true) })));
        harness.search_width = opts.search_width;
        harness.on_event = opts.on_event.clone();
        let checker = Arc::clone(&task.check);
        harness.verify = Some(Arc::new(move |workspace| {
            let check = checker(workspace);
            Box::pin(async move {
                let result = check.await?;
                Ok(Verification {
                    ok: result.ok,
                    reason: result.reason,
                })
            })
        }));
        let result = Harness::new(harness)?.run(&task.prompt, None).await?;
        let check = if result.status == RunStatus::Completed {
            (task.check)(workspace.path().to_path_buf())
                .await
                .unwrap_or_else(|error| CheckResult {
                    ok: false,
                    reason: format!("checker failed: {error}"),
                })
        } else {
            CheckResult {
                ok: false,
                reason: format!("run {}: {}", result.status.as_str(), result.summary),
            }
        };
        let record = EvalRecord {
            task: task.name,
            stage: task.stage,
            status: result.status,
            summary: result.summary,
            check,
            turns: result.turns,
            requests: result.requests,
            input_tokens: result.usage.input_tokens,
            duration_ms: result.duration_ms,
            run_id: result.id,
            commit: commit.clone(),
            started_at: result.started_at,
            search_width: opts.search_width,
        };
        records.push(record);
        let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer_pretty(&mut temporary, &records)?;
        writeln!(temporary)?;
        temporary.persist(&file).map_err(|error| error.error)?;
        if let Some(on_record) = &opts.on_record
            && let Some(record) = records.last()
        {
            on_record(record);
        }
    }
    Ok(records)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deltas {
    pub requests: i128,
    pub duration_ms: i128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareRow {
    pub task: String,
    pub a: Option<EvalRecord>,
    pub b: Option<EvalRecord>,
    pub deltas: Option<Deltas>,
}

#[must_use]
pub fn compare_records(a: &[EvalRecord], b: &[EvalRecord]) -> Vec<CompareRow> {
    let left: BTreeMap<_, _> = a.iter().map(|record| (&record.task, record)).collect();
    let right: BTreeMap<_, _> = b.iter().map(|record| (&record.task, record)).collect();
    let mut names: Vec<_> = left.keys().chain(right.keys()).copied().collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|task| {
            let a = left.get(task).copied().cloned();
            let b = right.get(task).copied().cloned();
            let deltas = a.as_ref().zip(b.as_ref()).map(|(a, b)| Deltas {
                requests: i128::from(b.requests) - i128::from(a.requests),
                duration_ms: i128::from(b.duration_ms) - i128::from(a.duration_ms),
            });
            CompareRow {
                task: task.clone(),
                a,
                b,
                deltas,
            }
        })
        .collect()
}

#[must_use]
pub fn format_comparison(rows: &[CompareRow]) -> String {
    let mut lines = vec![
        "| task | pass | requests | duration | status |".to_owned(),
        "| --- | --- | --- | --- | --- |".to_owned(),
    ];
    for row in rows {
        let cell = |format: fn(&EvalRecord) -> String| {
            format!(
                "{} \u{2192} {}",
                row.a.as_ref().map_or_else(|| "absent".to_owned(), format),
                row.b.as_ref().map_or_else(|| "absent".to_owned(), format)
            )
        };
        let (requests, duration) = row.deltas.as_ref().map_or_else(
            || (String::new(), String::new()),
            |deltas| {
                (
                    format!(" ({:+})", deltas.requests),
                    format!(
                        " ({}{})",
                        if deltas.duration_ms < 0 { "-" } else { "+" },
                        timing::format_duration(
                            u64::try_from(deltas.duration_ms.unsigned_abs()).unwrap_or(u64::MAX)
                        )
                    ),
                )
            },
        );
        lines.push(format!(
            "| {} | {} | {}{} | {}{} | {} |",
            row.task,
            cell(|record| if record.check.ok { "pass" } else { "fail" }.to_owned()),
            cell(|record| record.requests.to_string()),
            requests,
            cell(|record| timing::format_duration(record.duration_ms)),
            duration,
            cell(|record| record.status.as_str().to_owned())
        ));
    }
    format!("{}\n", lines.join("\n"))
}
