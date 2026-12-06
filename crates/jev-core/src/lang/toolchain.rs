use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use jev_sdk::{Error, Signal};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::env;

const MAX_STDERR_BYTES: usize = 8000;

pub struct ToolRun<'a> {
    pub name: &'a str,
    pub signal: &'a Signal,
    pub timeout: Duration,
    pub cwd: Option<&'a Path>,
    pub env: &'a [(&'a str, &'a str)],
    pub missing: Option<&'a str>,
}

#[derive(Debug)]
pub enum ToolError {
    Io(io::Error),
    Validation(Error),
}

impl ToolError {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

impl From<ToolError> for Error {
    fn from(error: ToolError) -> Self {
        match error {
            ToolError::Io(error) => Self::failed(error.to_string()),
            ToolError::Validation(error) => error,
        }
    }
}

pub async fn run_tool(
    cmd: &str,
    args: &[&str],
    options: ToolRun<'_>,
) -> std::result::Result<(), ToolError> {
    if options.signal.aborted() {
        return Err(ToolError::Validation(Error::Cancelled {
            message: options.signal.reason().unwrap_or_default(),
        }));
    }

    let mut command = Command::new(cmd);
    command
        .args(args)
        .env_clear()
        .envs(env::sanitized_env())
        .envs(options.env.iter().copied());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = options.cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound
            && let Some(message) = options.missing
        {
            return ToolError::Validation(Error::failed(message));
        }
        ToolError::Io(error)
    })?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Validation(Error::failed("Validator stderr was not piped.")))?;
    let collect_stderr = async move {
        let mut tail = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = stderr.read(&mut buffer).await.map_err(ToolError::Io)?;
            if count == 0 {
                return Ok::<_, ToolError>(tail);
            }
            tail.extend_from_slice(&buffer[..count]);
            if tail.len() > MAX_STDERR_BYTES {
                tail.drain(..tail.len() - MAX_STDERR_BYTES);
            }
        }
    };
    let wait = async {
        tokio::select! {
            biased;
            () = options.signal.cancelled() => Err(ToolError::Validation(Error::Cancelled { message: options.signal.reason().unwrap_or_default() })),
            () = tokio::time::sleep(options.timeout) => Err(ToolError::Validation(Error::failed(format!("{} validation timed out.", options.name)))),
            status = child.wait() => status.map_err(ToolError::Io),
        }
    };
    let outcome = async {
        let (status, stderr) = tokio::try_join!(wait, collect_stderr)?;
        if options.signal.aborted() {
            return Err(ToolError::Validation(Error::Cancelled {
                message: options.signal.reason().unwrap_or_default(),
            }));
        }
        if !status.success() {
            let detail = String::from_utf8_lossy(&stderr);
            let detail = detail.trim();
            let detail = if detail.is_empty() {
                format!("exit {status}")
            } else {
                detail.to_owned()
            };
            return Err(ToolError::Validation(Error::failed(format!(
                "{} validation failed: {detail}",
                options.name
            ))));
        }
        Ok(())
    }
    .await;
    if outcome.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    outcome
}

pub fn temp_dir(prefix: &str) -> jev_sdk::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|error| Error::failed(error.to_string()))
}

pub async fn write_file(path: impl AsRef<Path>, content: &str) -> jev_sdk::Result<()> {
    tokio::fs::write(path, content)
        .await
        .map_err(|error| Error::failed(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_failure_with_bounded_stderr() {
        let error: Error = run_tool(
            "sh",
            &["-c", "printf 'broken validator' >&2; exit 7"],
            ToolRun {
                name: "Test",
                signal: &Signal::never(),
                timeout: Duration::from_secs(2),
                cwd: None,
                env: &[],
                missing: None,
            },
        )
        .await
        .unwrap_err()
        .into();
        assert!(
            error
                .message()
                .contains("Test validation failed: broken validator")
        );
        let error: Error = run_tool(
            "sh",
            &[
                "-c",
                "i=0; while [ $i -lt 9000 ]; do printf x >&2; i=$((i+1)); done; exit 1",
            ],
            ToolRun {
                name: "Test",
                signal: &Signal::never(),
                timeout: Duration::from_secs(5),
                cwd: None,
                env: &[],
                missing: None,
            },
        )
        .await
        .unwrap_err()
        .into();
        assert_eq!(
            error.message().len(),
            "Test validation failed: ".len() + MAX_STDERR_BYTES
        );
    }

    #[tokio::test]
    async fn reports_missing_tools_timeout_and_cancellation() {
        let error = run_tool(
            "jev-nonexistent-validator",
            &[],
            ToolRun {
                name: "Test",
                signal: &Signal::never(),
                timeout: Duration::from_secs(1),
                cwd: None,
                env: &[],
                missing: None,
            },
        )
        .await
        .unwrap_err();
        assert!(error.is_missing());
        let error: Error = run_tool(
            "jev-nonexistent-validator",
            &[],
            ToolRun {
                name: "Test",
                signal: &Signal::never(),
                timeout: Duration::from_secs(1),
                cwd: None,
                env: &[],
                missing: Some("Install validator."),
            },
        )
        .await
        .unwrap_err()
        .into();
        assert_eq!(error.message(), "Install validator.");
        let error: Error = run_tool(
            "sh",
            &["-c", "while :; do :; done"],
            ToolRun {
                name: "Test",
                signal: &Signal::never(),
                timeout: Duration::from_millis(10),
                cwd: None,
                env: &[],
                missing: None,
            },
        )
        .await
        .unwrap_err()
        .into();
        assert!(error.message().contains("timed out"));
        let error: Error = run_tool(
            "sh",
            &["-c", "while :; do :; done"],
            ToolRun {
                name: "Test",
                signal: &Signal::timeout(10),
                timeout: Duration::from_secs(2),
                cwd: None,
                env: &[],
                missing: None,
            },
        )
        .await
        .unwrap_err()
        .into();
        assert!(error.is_cancelled());
    }

    #[test]
    fn temporary_directories_are_removed_after_errors() {
        let path = {
            let dir = temp_dir("jev-validator-test-").unwrap();
            let path = dir.path().to_owned();
            assert!(path.exists());
            path
        };
        assert!(!path.exists());
    }
}
