use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use futures_util::future::BoxFuture;
use rustix::process::{self, Pid, Signal as ProcessSignal};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::Instant;

use crate::env;
use crate::signal::Signal;
use crate::types::{Error, OutputHook, Result, Stream, ToolResult};

use super::check_signal;

const MAX_TIMEOUT_MS: u64 = 600_000;
const TERMINATION_GRACE: Duration = Duration::from_millis(500);

struct ProcessGroup {
    pid: Pid,
    armed: bool,
}

impl ProcessGroup {
    fn terminate(&self, signal: ProcessSignal) -> Option<String> {
        self.terminate_with(signal, process::kill_process_group, process::kill_process)
    }

    fn terminate_with(
        &self,
        signal: ProcessSignal,
        send_group: impl FnOnce(Pid, ProcessSignal) -> rustix::io::Result<()>,
        send_child: impl FnOnce(Pid, ProcessSignal) -> rustix::io::Result<()>,
    ) -> Option<String> {
        match send_group(self.pid, signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => None,
            Err(error) => {
                let _ = send_child(self.pid, signal);
                let code = if error == rustix::io::Errno::PERM {
                    "EPERM".to_owned()
                } else {
                    error.to_string()
                };
                Some(format!("Could not terminate the command group: {code}."))
            }
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.terminate(ProcessSignal::KILL);
        }
    }
}

#[derive(Default)]
struct Captured {
    bytes: u64,
    retained: Vec<u8>,
    pending_utf8: Vec<u8>,
}

impl Captured {
    fn append(&mut self, data: &[u8], limit: usize) -> String {
        self.bytes += u64::try_from(data.len()).unwrap_or(u64::MAX);
        let count = data.len().min(limit.saturating_sub(self.retained.len()));
        let retained = &data[..count];
        self.retained.extend_from_slice(retained);
        self.pending_utf8.extend_from_slice(retained);
        self.decode(false)
    }

    fn decode(&mut self, finished: bool) -> String {
        let mut text = String::new();
        let mut consumed = 0;
        while consumed < self.pending_utf8.len() {
            let remaining = &self.pending_utf8[consumed..];
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    text.push_str(valid);
                    consumed = self.pending_utf8.len();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    text.push_str(&String::from_utf8_lossy(&remaining[..valid]));
                    consumed += valid;
                    if let Some(invalid) = error.error_len() {
                        text.push('\u{fffd}');
                        consumed += invalid;
                    } else if finished {
                        text.push('\u{fffd}');
                        consumed = self.pending_utf8.len();
                    } else {
                        break;
                    }
                }
            }
        }
        self.pending_utf8.drain(..consumed);
        text
    }

    fn truncated(&self) -> bool {
        self.bytes > u64::try_from(self.retained.len()).unwrap_or(u64::MAX)
    }
}

pub async fn run_bash(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
    signal: &Signal,
    max_output_bytes: usize,
    on_output: Option<&OutputHook>,
) -> Result<ToolResult> {
    check_signal(signal)?;
    if command.is_empty() || command.contains('\0') {
        return Err(Error::failed(
            "Bash command must be nonempty and contain no NUL bytes.",
        ));
    }
    if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(Error::failed("Invalid Bash timeout."));
    }
    if max_output_bytes == 0 {
        return Err(Error::failed("Invalid output limit."));
    }
    if !tokio::fs::metadata(cwd).await?.is_dir() {
        return Err(Error::failed("Bash cwd must be a directory."));
    }
    let mut process = Command::new("bash");
    env::sanitize_command(&mut process);
    let mut child = process
        .args(["-c", command])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .ok_or_else(|| Error::failed("Bash process has no PID."))?;
    let mut group = ProcessGroup { pid, armed: true };
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::failed("Bash stdout was not piped."))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::failed("Bash stderr was not piped."))?;
    let mut out = Captured::default();
    let mut err = Captured::default();
    let mut out_buffer = [0; 8192];
    let mut err_buffer = [0; 8192];
    let mut out_done = false;
    let mut err_done = false;
    let mut status = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut output_error = None;
    let mut termination_error = None;
    let mut force_at = None;
    let mut forced = false;
    let mut queue = VecDeque::new();
    let mut callback: Option<BoxFuture<'static, Result<()>>> = None;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if callback.is_none()
            && output_error.is_none()
            && let Some((stream, text)) = queue.pop_front()
            && let Some(on_output) = on_output
        {
            callback = Some(on_output(stream, text));
        }
        if status.is_some() && out_done && err_done && callback.is_none() && queue.is_empty() {
            break;
        }
        let stopping = timed_out || cancelled || output_error.is_some();
        tokio::select! {
            biased;
            () = signal.cancelled(), if !cancelled => { cancelled = true; }
            () = tokio::time::sleep_until(deadline), if !stopping => { timed_out = true; }
            () = tokio::time::sleep_until(force_at.unwrap_or(deadline)), if force_at.is_some() && !forced => {
                termination_error = group.terminate(ProcessSignal::KILL).or(termination_error);
                forced = true;
            }
            result = async { match callback.as_mut() { Some(callback) => callback.await, None => std::future::pending().await } }, if callback.is_some() => {
                callback = None;
                if let Err(error) = result {
                    output_error = Some(error);
                    queue.clear();
                }
            }
            result = child.wait(), if status.is_none() => { status = Some(result?); }
            count = stdout.read(&mut out_buffer), if !out_done => {
                let count = count?;
                out_done = count == 0;
                let text = if out_done { out.decode(true) } else { out.append(&out_buffer[..count], max_output_bytes) };
                if !text.is_empty() && on_output.is_some() && output_error.is_none() { queue.push_back((Stream::Stdout, text)); }
            }
            count = stderr.read(&mut err_buffer), if !err_done => {
                let count = count?;
                err_done = count == 0;
                let text = if err_done { err.decode(true) } else { err.append(&err_buffer[..count], max_output_bytes) };
                if !text.is_empty() && on_output.is_some() && output_error.is_none() { queue.push_back((Stream::Stderr, text)); }
            }
        }
        if (timed_out || cancelled || output_error.is_some()) && force_at.is_none() {
            termination_error = group.terminate(ProcessSignal::TERM).or(termination_error);
            force_at = Some(Instant::now() + TERMINATION_GRACE);
        }
    }
    if timed_out || cancelled || output_error.is_some() {
        let _ = group.terminate(ProcessSignal::KILL);
    }
    group.armed = false;
    if let Some(error) = output_error {
        return Err(error);
    }
    let status = status.ok_or_else(|| Error::failed("Bash exited without a status."))?;
    let truncated = out.truncated() || err.truncated();
    let exit_signal = status.signal().map(|signal| {
        ProcessSignal::from_named_raw(signal).map_or_else(
            || signal.to_string(),
            |signal| {
                let name = format!("{signal:?}");
                let name = name.trim_matches('"').trim_start_matches("Signal::");
                let name = match name {
                    "ABORT" => "ABRT",
                    "ALARM" => "ALRM",
                    "VTALARM" => "VTALRM",
                    "CHILD" => "CHLD",
                    "POWER" => "PWR",
                    other => other,
                };
                format!("SIG{name}")
            },
        )
    });
    let mut output = vec![String::from_utf8_lossy(&out.retained).into_owned()];
    if !err.retained.is_empty() {
        output.push(format!(
            "stderr:\n{}",
            String::from_utf8_lossy(&err.retained)
        ));
    }
    if cancelled {
        output.push("Cancelled.".to_owned());
    } else if timed_out {
        output.push(format!("Timed out after {timeout_ms}ms."));
    }
    if let Some(error) = &termination_error {
        output.push(error.clone());
    }
    if truncated {
        output.push("[output truncated]".to_owned());
    }
    Ok(ToolResult {
        ok: status.success() && !timed_out && !cancelled && termination_error.is_none(),
        output: output
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        data: Some(serde_json::from_value(
            json!({"exitCode":status.code(),"signal":exit_signal,"timedOut":timed_out,"cancelled":cancelled,"truncated":truncated,"stdoutBytes":out.bytes,"stderrBytes":err.bytes}),
        )?),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use rustix::process::{Pid, Signal as ProcessSignal};

    use super::{Captured, ProcessGroup};
    use crate::error::{Error, Result};

    #[test]
    fn permission_errors_try_the_child_and_missing_groups_are_harmless() -> Result<()> {
        let group = ProcessGroup {
            pid: Pid::from_raw(12345).ok_or_else(|| Error::failed("Invalid test PID"))?,
            armed: false,
        };
        let attempted = Cell::new(false);
        let error = group.terminate_with(
            ProcessSignal::TERM,
            |_, _| Err(rustix::io::Errno::PERM),
            |_, _| {
                attempted.set(true);
                Err(rustix::io::Errno::SRCH)
            },
        );
        assert_eq!(
            error.as_deref(),
            Some("Could not terminate the command group: EPERM.")
        );
        assert!(attempted.get());
        attempted.set(false);
        assert!(
            group
                .terminate_with(
                    ProcessSignal::KILL,
                    |_, _| Err(rustix::io::Errno::SRCH),
                    |_, _| {
                        attempted.set(true);
                        Ok(())
                    }
                )
                .is_none()
        );
        assert!(!attempted.get());
        Ok(())
    }

    #[test]
    fn retained_utf8_decodes_across_reads_and_flushes_incomplete_endings() {
        let mut captured = Captured::default();
        assert_eq!(captured.append(&[0xf0, 0x9f], 4), "");
        assert_eq!(captured.append(&[0x8c, 0x8d, b'x'], 4), "\u{1f30d}");
        assert!(captured.truncated());
        assert_eq!(captured.bytes, 5);
        assert_eq!(captured.decode(true), "");
        let mut captured = Captured::default();
        assert_eq!(captured.append(&[0xf0, 0x9f, 0x8c, 0x8d], 3), "");
        assert_eq!(captured.decode(true), "\u{fffd}");
        let mut captured = Captured::default();
        assert_eq!(captured.append(&[0xff, b'a', 0xc3], 8), "\u{fffd}a");
        assert_eq!(captured.append(&[0xa9], 8), "\u{e9}");
    }
}
