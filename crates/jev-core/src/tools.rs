use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::python_ast::{parse_manifest, validate_python_project};
use crate::signal::Signal;
use crate::types::{
    Error, Field, FieldKind, Result, Tool, ToolArgs, ToolContext, ToolEffect, ToolResult,
};
use crate::workspace::list_workspace;

mod bash;

pub use bash::run_bash;

fn check_signal(signal: &Signal) -> Result<()> {
    if signal.aborted() {
        return Err(Error::Cancelled {
            message: signal
                .reason()
                .unwrap_or_else(|| "Run cancelled.".to_owned()),
        });
    }
    Ok(())
}

fn text<'a>(args: &'a ToolArgs, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::failed(format!("{key} must be a string.")))
}

fn number(args: &ToolArgs, key: &str, fallback: u64) -> Result<u64> {
    let Some(value) = args.get(key).filter(|value| !value.is_null()) else {
        return Ok(fallback);
    };
    let value = value
        .as_f64()
        .filter(|value| {
            value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0
        })
        .ok_or_else(|| Error::failed(format!("{key} must be an integer.")))?;
    if value == 0.0 {
        return Ok(0);
    }
    value
        .to_string()
        .parse()
        .map_err(|_| Error::failed("Invalid numeric range."))
}

struct Staged {
    path: PathBuf,
    temp: tempfile::NamedTempFile,
    backup: Option<PathBuf>,
    moved: bool,
    committed: bool,
}

impl Staged {
    fn new(path: &Path, contents: &str, signal: &Signal, backup: bool) -> Result<Self> {
        check_signal(signal)?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let existing = match fs::symlink_metadata(path) {
            Ok(info) if info.is_file() => Some(info.permissions()),
            Ok(_) => {
                return Err(Error::failed(format!(
                    "Cannot write {}: not a regular file.",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix(".jev-").suffix(".tmp");
        builder.permissions(fs::Permissions::from_mode(0o644));
        let mut temp = builder.tempfile_in(parent)?;
        if let Some(permissions) = &existing {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(permissions.mode() & 0o777))?;
        }
        temp.write_all(contents.as_bytes())?;
        temp.as_file().sync_all()?;
        let backup = (existing.is_some() && backup).then(|| temp.path().with_extension("bak"));
        Ok(Self {
            path: path.to_path_buf(),
            temp,
            backup,
            moved: false,
            committed: false,
        })
    }

    fn commit(&mut self) -> Result<()> {
        if let Some(backup) = &self.backup {
            fs::rename(&self.path, backup)?;
            self.moved = true;
        }
        fs::rename(self.temp.path(), &self.path)?;
        self.committed = true;
        Ok(())
    }

    fn undo(&self) -> Result<()> {
        if let Some(backup) = &self.backup {
            if self.moved {
                fs::rename(backup, &self.path)?;
            }
        } else if self.committed {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

pub async fn atomic_write(path: &Path, contents: &str, signal: &Signal) -> Result<()> {
    atomic_write_all(&[(path.to_path_buf(), contents.to_owned())], signal).await
}

pub async fn atomic_write_all(entries: &[(PathBuf, String)], signal: &Signal) -> Result<()> {
    let entries = entries.to_vec();
    let signal = signal.clone();
    tokio::task::spawn_blocking(move || {
        let mut staged = entries
            .iter()
            .map(|(path, contents)| Staged::new(path, contents, &signal, entries.len() > 1))
            .collect::<Result<Vec<_>>>()?;
        check_signal(&signal)?;
        commit_all(&mut staged)?;
        for item in staged {
            if let Some(backup) = item.backup {
                fs::remove_file(backup)?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| Error::failed(error.to_string()))?
}

fn commit_all(staged: &mut [Staged]) -> Result<()> {
    for index in 0..staged.len() {
        if let Err(error) = staged[index].commit() {
            for item in staged.iter().rev() {
                let _ = item.undo();
            }
            return Err(error);
        }
    }
    Ok(())
}

#[must_use]
pub fn auto_approved(tool: &Tool, confirm_writes: Option<bool>) -> bool {
    tool.effect != ToolEffect::Shell
        && !(confirm_writes.unwrap_or(false) && tool.effect == ToolEffect::Write)
}

fn numeric(description: &str, min: f64, max: Option<f64>, default: f64) -> Field {
    Field {
        description: description.to_owned(),
        kind: FieldKind::Number {
            min: Some(min),
            max,
            default: Some(default),
        },
    }
}

fn definition(
    name: &str,
    effect: ToolEffect,
    description: &str,
    fields: &[(&str, Field)],
    handler: crate::types::ToolHandler,
) -> Tool {
    Tool {
        name: name.to_owned(),
        effect,
        description: description.to_owned(),
        fields: fields
            .iter()
            .map(|(name, field)| ((*name).to_owned(), field.clone()))
            .collect(),
        handler,
    }
}

#[must_use]
pub fn built_in_tools() -> Vec<Tool> {
    let mut content = Field::string("Exact complete file contents, without presentation fences.");
    content.kind = FieldKind::String {
        allow_empty: Some(true),
        max_bytes: None,
    };
    let mut replacement = content.clone();
    replacement.description = "Exact replacement text. Empty deletes old_text.".to_owned();
    let manifest = Field::string("JSON manifest of relative .py paths to complete file contents.");
    vec![
        definition(
            "list_files",
            ToolEffect::Read,
            "List files under a workspace directory, excluding generated/dependency directories.",
            &[(
                "path",
                Field::string("Directory to list. Use . for the workspace root."),
            )],
            Arc::new(|args, context| Box::pin(list_files(args, context))),
        ),
        definition(
            "read_file",
            ToolEffect::Read,
            "Read an existing UTF-8 file with byte offsets. Read before editing.",
            &[
                ("path", Field::string("File path to read.")),
                (
                    "offset",
                    numeric("Starting byte offset. Empty means 0.", 0.0, None, 0.0),
                ),
                (
                    "limit",
                    numeric(
                        "Maximum bytes to read. Empty means 8000.",
                        1.0,
                        Some(32_000.0),
                        8000.0,
                    ),
                ),
            ],
            Arc::new(|args, context| Box::pin(read_file(args, context))),
        ),
        definition(
            "write_file",
            ToolEffect::Write,
            "Atomically create or replace a UTF-8 file of any language. Creates parent directories.",
            &[
                ("path", Field::string("Destination file path.")),
                ("content", content),
            ],
            Arc::new(|args, context| Box::pin(write_file(args, context))),
        ),
        definition(
            "write_files",
            ToolEffect::Write,
            "Write a multi-module Python project (a package plus an entry script) as one validated set: all files or none. Use write_file for a single file.",
            &[("files", manifest)],
            Arc::new(|args, context| Box::pin(write_files(args, context))),
        ),
        definition(
            "edit_file",
            ToolEffect::Write,
            "Replace exactly one occurrence of old_text. Fails if absent or ambiguous; read the file first.",
            &[
                ("path", Field::string("Existing file path.")),
                (
                    "old_text",
                    Field::string(
                        "Exact text to replace, including whitespace; must occur exactly once.",
                    ),
                ),
                ("new_text", replacement),
            ],
            Arc::new(|args, context| Box::pin(edit_file(args, context))),
        ),
        definition(
            "bash",
            ToolEffect::Shell,
            "Execute any Bash command, including pipelines, scripts, installs, and tests. Observe the exit status and repair failures.",
            &[
                ("command", Field::string("Exact Bash command to execute.")),
                (
                    "cwd",
                    Field::string("Working directory relative to workspace; use . for its root."),
                ),
                (
                    "timeout_ms",
                    numeric(
                        "Timeout in milliseconds. Empty means 30000.",
                        1.0,
                        Some(600_000.0),
                        30_000.0,
                    ),
                ),
            ],
            Arc::new(|args, context| {
                Box::pin(async move {
                    run_bash(
                        text(args, "command")?,
                        &(context.resolve_path)(text(args, "cwd")?)?,
                        number(args, "timeout_ms", 30_000)?,
                        &context.signal,
                        32_000,
                        context.on_output.as_ref(),
                    )
                    .await
                })
            }),
        ),
        definition(
            "set_plan",
            ToolEffect::Read,
            "Record or revise a short plan and progress. Adapt it when requirements or tool results change.",
            &[(
                "plan",
                Field::string(
                    "Current steps with their statuses, concrete next action, and known blockers.",
                ),
            )],
            Arc::new(|args, _| {
                Box::pin(async move {
                    let plan = text(args, "plan")?;
                    Ok(ToolResult::ok(plan)
                        .with_data(serde_json::from_value(json!({"plan":plan}))?))
                })
            }),
        ),
    ]
}

async fn list_files(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let inventory = list_workspace(&(context.resolve_path)(text(args, "path")?)?, 300)?;
    let output = inventory.files.join("\n");
    Ok(ToolResult::ok(output).with_data(serde_json::from_value(
        json!({"files":inventory.files,"truncated":inventory.truncated}),
    )?))
}

async fn read_file(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let path = (context.resolve_path)(text(args, "path")?)?;
    let offset = number(args, "offset", 0)?;
    let limit = number(args, "limit", 8000)?;
    if !(1..=32_000).contains(&limit) {
        return Err(Error::failed("Invalid read range."));
    }
    tokio::task::spawn_blocking(move || {
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(Error::failed("Can only read regular files."));
        }
        let mut file = File::open(path)?;
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(Error::failed("Can only read regular files."));
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buffer = vec![0; usize::try_from(limit).map_err(|error| Error::failed(error.to_string()))?];
        let count = file.read(&mut buffer)?;
        let next = offset + u64::try_from(count).map_err(|error| Error::failed(error.to_string()))?;
        Ok(ToolResult::ok(String::from_utf8_lossy(&buffer[..count])).with_data(serde_json::from_value(json!({"offset":offset,"bytesRead":count,"totalBytes":info.len(),"nextOffset":next,"truncated":next < info.len()}))?))
    }).await.map_err(|error| Error::failed(error.to_string()))?
}

async fn write_file(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let path = text(args, "path")?;
    let resolved = (context.resolve_path)(path)?;
    let content = text(args, "content")?;
    atomic_write(&resolved, content, &context.signal).await?;
    Ok(
        ToolResult::ok(format!("Wrote {} bytes to {path}.", content.len())).with_data(
            serde_json::from_value(json!({"path":resolved,"bytes":content.len()}))?,
        ),
    )
}

async fn write_files(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let files = parse_manifest(text(args, "files")?)?;
    let mut entries = Vec::new();
    let mut canonical = IndexMap::new();
    for path in files.keys() {
        let resolved = (context.resolve_path)(path)?;
        if let Some(prior) = canonical.insert(resolved.clone(), path) {
            return Err(Error::failed(format!(
                "Manifest entries {prior} and {path} resolve to the same file."
            )));
        }
        entries.push((resolved, files[path].clone()));
    }
    validate_python_project(&files, &context.signal, None, &context.run_context).await?;
    atomic_write_all(&entries, &context.signal).await?;
    let bytes: usize = files.values().map(String::len).sum();
    let names = files.keys().cloned().collect::<Vec<_>>();
    Ok(ToolResult::ok(format!(
        "Wrote {} files:\n{}",
        files.len(),
        names.join("\n")
    ))
    .with_data(serde_json::from_value(
        json!({"paths":names,"bytes":bytes}),
    )?))
}

async fn edit_file(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let path = text(args, "path")?;
    let resolved = (context.resolve_path)(path)?;
    let info = tokio::fs::symlink_metadata(&resolved).await?;
    if !info.is_file() || info.len() > 2_000_000 {
        return Err(Error::failed(
            "Edit requires a regular file of at most 2MB.",
        ));
    }
    let before = text(args, "old_text")?;
    let after = text(args, "new_text")?;
    let content = String::from_utf8_lossy(&tokio::fs::read(&resolved).await?).into_owned();
    let first = content.find(before);
    if before.is_empty() || first.is_none() || first != content.rfind(before) {
        return Err(Error::failed(
            "old_text must occur exactly once; read the file and try a more specific edit.",
        ));
    }
    let updated = content.replacen(before, after, 1);
    atomic_write(&resolved, &updated, &context.signal).await?;
    Ok(ToolResult::ok(format!("Edited {path}.")))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Staged, auto_approved, built_in_tools, commit_all};
    use crate::error::Result;
    use crate::signal::Signal;

    #[test]
    fn failed_commit_restores_backups_and_removes_new_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let first = root.path().join("first.txt");
        let new = root.path().join("new.txt");
        let last = root.path().join("last.txt");
        fs::write(&first, "first original")?;
        fs::write(&last, "last original")?;
        let signal = Signal::never();
        let mut staged = vec![
            Staged::new(&first, "changed", &signal, true)?,
            Staged::new(&new, "new", &signal, true)?,
            Staged::new(&last, "changed", &signal, true)?,
        ];
        fs::remove_file(staged[2].temp.path())?;
        assert!(commit_all(&mut staged).is_err());
        drop(staged);
        assert_eq!(fs::read_to_string(first)?, "first original");
        assert_eq!(fs::read_to_string(last)?, "last original");
        assert!(!new.exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn built_in_auto_approval_depends_on_effect_and_confirm_writes() {
        let tools = built_in_tools();
        let find = |name: &str| tools.iter().find(|tool| tool.name == name).unwrap();
        assert!(auto_approved(find("read_file"), Some(true)));
        assert!(auto_approved(find("write_file"), Some(false)));
        assert!(!auto_approved(find("write_file"), Some(true)));
        assert!(!auto_approved(find("bash"), Some(false)));
    }
}
