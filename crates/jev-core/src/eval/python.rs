use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use jev_sdk::{Error, Result};
use rustix::process::{self, Pid, Signal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::Instant;

use crate::env;

pub type StartHook = Box<dyn FnMut() -> Result<Option<String>> + Send>;
pub type LineHook = Box<dyn FnMut(&str) -> Result<Option<String>> + Send>;

pub struct RunPythonOptions {
    pub timeout_ms: u64,
    pub stdin: Option<String>,
    pub on_start: Option<StartHook>,
    pub on_line: Option<LineHook>,
}

impl RunPythonOptions {
    #[must_use]
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            timeout_ms,
            stdin: None,
            on_start: None,
            on_line: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPythonResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

struct ProcessGroup {
    pid: Pid,
    armed: bool,
}

impl ProcessGroup {
    fn kill(&self) -> Result<()> {
        match process::kill_process_group(self.pid, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(_) => process::kill_process(self.pid, Signal::KILL)
                .or_else(|error| {
                    if error == rustix::io::Errno::SRCH {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .map_err(|error| Error::failed(format!("Could not kill Python process: {error}"))),
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.kill();
        }
    }
}

fn queue_lines(
    pending: &mut Vec<u8>,
    finished: bool,
    hook: &mut Option<LineHook>,
    input: &mut VecDeque<Vec<u8>>,
) -> Result<()> {
    while let Some(end) = pending
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|end| end + 1)
        .or_else(|| (finished && !pending.is_empty()).then_some(pending.len()))
    {
        let bytes: Vec<_> = pending.drain(..end).collect();
        let text = String::from_utf8_lossy(&bytes);
        let line = text.strip_suffix('\n').unwrap_or(&text);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(hook) = hook
            && let Some(reply) = hook(line)?
            && !reply.is_empty()
        {
            input.push_back(reply.into_bytes());
        }
    }
    Ok(())
}

pub async fn run_python(
    workspace: &Path,
    args: &[&str],
    mut opts: RunPythonOptions,
) -> Result<RunPythonResult> {
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(opts.timeout_ms))
        .ok_or_else(|| Error::failed("Invalid Python timeout."))?;
    let mut command = Command::new("python3");
    env::sanitize_command(&mut command);
    let child = command
        .arg("-u")
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            return Ok(RunPythonResult {
                code: None,
                stdout: String::new(),
                stderr: error.to_string(),
                timed_out: false,
            });
        }
    };
    let pid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(Pid::from_raw)
        .ok_or_else(|| Error::failed("Python process has no PID."))?;
    let mut group = ProcessGroup { pid, armed: true };
    let mut stdin = child.stdin.take();
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::failed("Python stdout was not piped."))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::failed("Python stderr was not piped."))?;
    let mut input = VecDeque::new();
    let close_input = opts.stdin.is_some();
    if let Some(text) = opts.stdin.filter(|text| !text.is_empty()) {
        input.push_back(text.into_bytes());
    }
    if let Some(start) = &mut opts.on_start
        && let Some(text) = start()?.filter(|text| !text.is_empty())
        && !close_input
    {
        input.push_back(text.into_bytes());
    }
    let mut written = 0;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut pending = Vec::new();
    let mut out_buffer = [0; 8192];
    let mut err_buffer = [0; 8192];
    let mut out_done = false;
    let mut err_done = false;
    let mut status = None;
    let mut timed_out = false;
    while status.is_none() || !out_done || !err_done {
        if close_input && input.is_empty() {
            stdin = None;
        }
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline), if !timed_out => {
                timed_out = true;
                let _ = group.kill();
                stdin = None;
            }
            result = child.wait(), if status.is_none() => { status = Some(result?); }
            count = stdout.read(&mut out_buffer), if !out_done => {
                let count = count?;
                out_done = count == 0;
                out.extend_from_slice(&out_buffer[..count]);
                if opts.on_line.is_some() {
                    pending.extend_from_slice(&out_buffer[..count]);
                    queue_lines(&mut pending, out_done, &mut opts.on_line, &mut input)?;
                }
            }
            count = stderr.read(&mut err_buffer), if !err_done => {
                let count = count?;
                err_done = count == 0;
                err.extend_from_slice(&err_buffer[..count]);
            }
            result = async {
                match (stdin.as_mut(), input.front()) {
                    (Some(stdin), Some(bytes)) => stdin.write(&bytes[written..]).await,
                    _ => std::future::pending().await,
                }
            }, if stdin.is_some() && !input.is_empty() => {
                match result {
                    Ok(0) | Err(_) => { stdin = None; input.clear(); }
                    Ok(count) => {
                        written += count;
                        if input.front().is_some_and(|bytes| written == bytes.len()) {
                            input.pop_front();
                            written = 0;
                        }
                    }
                }
            }
        }
    }
    group.armed = false;
    Ok(RunPythonResult {
        code: status.and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        timed_out,
    })
}
