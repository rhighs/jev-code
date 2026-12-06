use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use jev_sdk::Signal;
use serde_json::{Value, json};

use crate::python_ast::{parse_manifest, validate_python_project};
use crate::types::{
    Error, Field, FieldKind, Result, Tool, ToolArgs, ToolContext, ToolEffect, ToolResult,
};
use crate::workspace::{list_workspace, resolve_workspace_path};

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
    value
        .to_string()
        .parse()
        .map_err(|_| Error::failed("Invalid read range."))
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
        let existing = match fs::metadata(path) {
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o644));
        }
        let mut temp = builder.tempfile_in(parent)?;
        if let Some(permissions) = &existing {
            temp.as_file().set_permissions(permissions.clone())?;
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
        for index in 0..staged.len() {
            if let Err(error) = staged[index].commit() {
                for item in staged.iter().rev() {
                    let _ = item.undo();
                }
                return Err(error);
            }
        }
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
    let mut content = Field::string("Exact UTF-8 content.");
    content.kind = FieldKind::String {
        allow_empty: Some(true),
        max_bytes: None,
    };
    let mut replacement = content.clone();
    replacement.description = "Replacement text; may be empty.".to_owned();
    let mut manifest = Field::string(
        "JSON object mapping relative .py paths (identifier segments, no traversal) to their full UTF-8 content. The entire project is AST-validated (syntax, local imports resolve) before any file is written.",
    );
    manifest.kind = FieldKind::String {
        allow_empty: None,
        max_bytes: Some(256_000),
    };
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
                ("path", Field::string("File path to write.")),
                ("content", content),
            ],
            Arc::new(|args, context| Box::pin(write_file(args, context))),
        ),
        definition(
            "write_files",
            ToolEffect::Write,
            "Write a multi-file Python project together: AST-validates every file and checks that all local imports resolve within the manifest before writing anything. Use for projects with multiple modules instead of separate write_file calls, so filenames and imports stay consistent.",
            &[("files", manifest)],
            Arc::new(|args, context| Box::pin(write_files(args, context))),
        ),
        definition(
            "edit_file",
            ToolEffect::Write,
            "Replace one exact, unique substring in an existing file. Read the file first.",
            &[
                ("path", Field::string("File path to edit.")),
                ("old_text", Field::string("Exact substring occurring once.")),
                ("new_text", replacement),
            ],
            Arc::new(|args, context| Box::pin(edit_file(args, context))),
        ),
        definition(
            "set_plan",
            ToolEffect::Read,
            "Publish a short plan or progress checklist.",
            &[("plan", Field::string("Plan/checklist text."))],
            Arc::new(|args, _| Box::pin(async move { Ok(ToolResult::ok(text(args, "plan")?)) })),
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
            serde_json::from_value(json!({"path":path,"bytes":content.len()}))?,
        ),
    )
}

async fn write_files(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let files = parse_manifest(text(args, "files")?)?;
    let mut paths = IndexMap::new();
    let mut seen = HashSet::new();
    for path in files.keys() {
        let resolved = (context.resolve_path)(path)?;
        let real = resolve_workspace_path(&context.workspace, path, false)?;
        if !seen.insert(real) {
            return Err(Error::failed(format!(
                "Manifest paths resolve to the same file: {path}"
            )));
        }
        match tokio::fs::symlink_metadata(&resolved).await {
            Ok(info) if !info.is_file() => {
                return Err(Error::failed(format!(
                    "Cannot write {path}: not a regular file."
                )));
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        paths.insert(path.clone(), resolved);
    }
    validate_python_project(&files, &context.signal, None, &context.run_context).await?;
    let entries = files
        .iter()
        .map(|(path, content)| (paths[path].clone(), content.clone()))
        .collect::<Vec<_>>();
    atomic_write_all(&entries, &context.signal).await?;
    let bytes: usize = files.values().map(String::len).sum();
    let names = files.keys().cloned().collect::<Vec<_>>();
    Ok(ToolResult::ok(format!(
        "Wrote {} files ({} bytes): {}.",
        files.len(),
        bytes,
        names.join(", ")
    ))
    .with_data(serde_json::from_value(
        json!({"paths":names,"bytes":bytes}),
    )?))
}

async fn edit_file(args: &ToolArgs, context: &ToolContext) -> Result<ToolResult> {
    let path = text(args, "path")?;
    let resolved = (context.resolve_path)(path)?;
    let before = text(args, "old_text")?;
    let after = text(args, "new_text")?;
    let content = String::from_utf8_lossy(&tokio::fs::read(&resolved).await?).into_owned();
    let first = content.find(before);
    if before.is_empty()
        || first.is_none_or(|first| {
            content[first..]
                .char_indices()
                .skip(1)
                .any(|(offset, _)| content[first + offset..].starts_with(before))
        })
    {
        return Err(Error::failed("old_text must occur exactly once."));
    }
    let updated = content.replacen(before, after, 1);
    atomic_write(&resolved, &updated, &context.signal).await?;
    Ok(ToolResult::ok(format!("Edited {path}."))
        .with_data(serde_json::from_value(json!({"path":path}))?))
}
