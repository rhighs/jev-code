use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jev_sdk::signal::Signal;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

use crate::env;
use crate::types::{Error, Result};

const PROGRAM: &str = include_str!("python_worker.py");
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_CRASH_LIMIT: u32 = 3;
const MAX_STDERR_BYTES: usize = 8_000;
const MAX_RESPONSE_BYTES: usize = 1_700_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PythonOperation {
    Unparse,
    Source,
    Project,
    Candidate,
}

impl PythonOperation {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unparse => "unparse",
            Self::Source => "source",
            Self::Project => "project",
            Self::Candidate => "candidate",
        }
    }

    fn default_max_bytes(self) -> usize {
        match self {
            Self::Unparse => 256_000,
            Self::Candidate => 512,
            Self::Source | Self::Project => 16,
        }
    }
}

#[derive(Clone)]
pub struct PythonCall {
    pub signal: Signal,
    pub max_bytes: Option<usize>,
    pub timeout_ms: Option<u64>,
}

impl PythonCall {
    #[must_use]
    pub fn new(signal: &Signal) -> Self {
        Self {
            signal: signal.clone(),
            max_bytes: None,
            timeout_ms: None,
        }
    }

    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

#[derive(Clone, Debug)]
pub struct PythonWorkerOptions {
    pub program: String,
    pub timeout_ms: u64,
    pub crash_limit: u32,
}

impl Default for PythonWorkerOptions {
    fn default() -> Self {
        Self {
            program: "python3".to_owned(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            crash_limit: DEFAULT_CRASH_LIMIT,
        }
    }
}

struct Pending {
    operation: PythonOperation,
    max_bytes: usize,
    reply: oneshot::Sender<Result<Value>>,
}

struct Live {
    generation: u64,
    pid: Option<u32>,
    requests: mpsc::UnboundedSender<Vec<u8>>,
    kill: oneshot::Sender<()>,
}

impl Live {
    fn stop(self) {
        let _ = self.kill.send(());
    }
}

#[derive(Default)]
struct State {
    live: Option<Live>,
    pending: HashMap<u64, Pending>,
    next_id: u64,
    generation: u64,
    spawns: u64,
    crashes: u32,
    fallback: bool,
    disposed: bool,
}

struct Shared {
    options: PythonWorkerOptions,
    state: Mutex<State>,
}

pub struct PythonWorker {
    shared: Arc<Shared>,
}

type Started = (u64, u64, oneshot::Receiver<Result<Value>>);

impl Default for PythonWorker {
    fn default() -> Self {
        Self::new(PythonWorkerOptions::default())
    }
}

impl Drop for PythonWorker {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl PythonWorker {
    #[must_use]
    pub fn new(options: PythonWorkerOptions) -> Self {
        Self {
            shared: Arc::new(Shared {
                options,
                state: Mutex::new(State {
                    next_id: 1,
                    ..State::default()
                }),
            }),
        }
    }

    #[must_use]
    pub fn alive(&self) -> bool {
        self.shared.lock().live.is_some()
    }

    #[must_use]
    pub fn using_fallback(&self) -> bool {
        self.shared.lock().fallback
    }

    #[must_use]
    pub fn spawn_count(&self) -> u64 {
        self.shared.lock().spawns
    }

    #[must_use]
    pub fn child_id(&self) -> Option<u32> {
        self.shared.lock().live.as_ref().and_then(|live| live.pid)
    }

    pub async fn run(
        &self,
        operation: PythonOperation,
        payload: &Value,
        call: PythonCall,
    ) -> Result<Value> {
        let max_bytes = call
            .max_bytes
            .unwrap_or_else(|| operation.default_max_bytes());
        let timeout_ms = call.timeout_ms.unwrap_or(self.shared.options.timeout_ms);
        let Some((generation, id, mut reply)) =
            self.shared
                .start(operation, payload, max_bytes, &call.signal)?
        else {
            return self
                .shared
                .one_shot(operation, payload, &call.signal, max_bytes, timeout_ms)
                .await;
        };
        tokio::select! {
            outcome = &mut reply => return received(outcome),
            () = call.signal.cancelled() => {
                self.shared.lock().pending.remove(&id);
                return Err(cancelled(&call.signal));
            }
            () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                self.shared.crash(generation, validation_error(&format!(
                    "worker timed out after {timeout_ms}ms; every in-flight call was rejected and the worker restarted"
                )));
            }
        }
        received(reply.await)
    }

    pub fn dispose(&self) {
        let mut state = self.shared.lock();
        if state.disposed {
            return;
        }
        state.disposed = true;
        if let Some(live) = state.live.take() {
            live.stop();
        }
        reject_all(&mut state, &disposed_error());
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.options.program);
        command
            .args(["-I", "-u", "-c", PROGRAM])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        env::sanitize_command(&mut command);
        command
    }

    fn start(
        self: &Arc<Self>,
        operation: PythonOperation,
        payload: &Value,
        max_bytes: usize,
        signal: &Signal,
    ) -> Result<Option<Started>> {
        let mut state = self.lock();
        if state.disposed {
            return Err(disposed_error());
        }
        if signal.aborted() {
            return Err(cancelled(signal));
        }
        if state.fallback {
            return Ok(None);
        }
        let live = match state.live.take() {
            Some(live) => live,
            None => match self.spawn_live(&mut state) {
                Ok(live) => live,
                Err(_) => {
                    state.fallback = true;
                    return Ok(None);
                }
            },
        };

        let id = state.next_id;
        state.next_id += 1;
        let (reply, receiver) = oneshot::channel();
        state.pending.insert(
            id,
            Pending {
                operation,
                max_bytes,
                reply,
            },
        );
        let _ = live
            .requests
            .send(request_line(id, operation, payload).into_bytes());
        let generation = live.generation;
        state.live = Some(live);
        Ok(Some((generation, id, receiver)))
    }

    fn spawn_live(self: &Arc<Self>, state: &mut State) -> Result<Live> {
        state.spawns += 1;
        let mut child = self.command().spawn()?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(Error::failed("Python serializer worker has no pipes."));
        };

        state.generation += 1;
        let generation = state.generation;
        let pid = child.id();
        let (requests, queue) = mpsc::unbounded_channel();
        let (kill, killed) = oneshot::channel();
        tokio::spawn(write_requests(Arc::clone(self), generation, stdin, queue));
        tokio::spawn(read_responses(
            Arc::clone(self),
            generation,
            child,
            stdout,
            stderr,
            killed,
        ));
        Ok(Live {
            generation,
            pid,
            requests,
            kill,
        })
    }

    fn crash(&self, generation: u64, error: Error) {
        let mut state = self.lock();
        if state
            .live
            .as_ref()
            .is_none_or(|live| live.generation != generation)
        {
            return;
        }
        if let Some(live) = state.live.take() {
            live.stop();
        }
        state.crashes += 1;
        if state.crashes >= self.options.crash_limit {
            state.fallback = true;
        }
        reject_all(&mut state, &error);
    }

    fn on_line(&self, generation: u64, line: &[u8]) {
        let Ok(response) = serde_json::from_slice::<Value>(line) else {
            self.crash(
                generation,
                validation_error("worker returned an invalid response line"),
            );
            return;
        };
        let Some(id) = response.get("id").and_then(Value::as_u64) else {
            self.crash(
                generation,
                validation_error("worker returned a response without a request id"),
            );
            return;
        };

        let pending = {
            let mut state = self.lock();
            if state
                .live
                .as_ref()
                .is_none_or(|live| live.generation != generation)
            {
                return;
            }
            state.pending.remove(&id)
        };
        if let Some(pending) = pending {
            let outcome = response_outcome(pending.operation, response, pending.max_bytes);
            let _ = pending.reply.send(outcome);
        }
    }

    async fn one_shot(
        &self,
        operation: PythonOperation,
        payload: &Value,
        signal: &Signal,
        max_bytes: usize,
        timeout_ms: u64,
    ) -> Result<Value> {
        self.lock().spawns += 1;
        let mut child = self.command().spawn().map_err(|error| {
            Error::failed(format!("Failed to start {}: {error}", self.options.program))
        })?;
        let mut stdin = child.stdin.take();
        let request = request_line(1, operation, payload);
        let exchange = async move {
            if let Some(stdin) = stdin.as_mut() {
                stdin.write_all(request.as_bytes()).await?;
            }
            drop(stdin);
            child.wait_with_output().await
        };

        let output = tokio::select! {
            output = exchange => output?,
            () = signal.cancelled() => return Err(cancelled(signal)),
            () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                return Err(validation_error(&format!("worker timed out after {timeout_ms}ms")));
            }
        };
        if output.stdout.len() > MAX_RESPONSE_BYTES {
            return Err(Error::limit(
                "Python serializer response exceeds its byte budget.",
            ));
        }

        let stderr = String::from_utf8_lossy(tail(&output.stderr))
            .trim()
            .to_owned();
        if !output.status.success() {
            let detail = if stderr.is_empty() {
                format!("exit {}", output.status)
            } else {
                stderr
            };
            return Err(validation_error(&detail));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .split('\n')
            .find(|part| !part.trim().is_empty())
            .unwrap_or_default();
        let Ok(response) = serde_json::from_str::<Value>(line) else {
            let detail = if stderr.is_empty() {
                "invalid response"
            } else {
                &stderr
            };
            return Err(validation_error(detail));
        };
        response_outcome(operation, response, max_bytes)
    }
}

async fn write_requests(
    shared: Arc<Shared>,
    generation: u64,
    mut stdin: ChildStdin,
    mut queue: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(request) = queue.recv().await {
        if let Err(error) = stdin.write_all(&request).await {
            shared.crash(
                generation,
                validation_error(&format!("worker stdin failed: {error}")),
            );
            return;
        }
    }
}

async fn read_responses(
    shared: Arc<Shared>,
    generation: u64,
    mut child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    mut killed: oneshot::Receiver<()>,
) {
    let stderr_tail = tokio::spawn(read_tail(stderr));
    let limit = (MAX_RESPONSE_BYTES + 1) as u64;
    let mut reader = BufReader::new(stdout).take(limit);
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.set_limit(limit);
        let read = tokio::select! {
            _ = &mut killed => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return;
            }
            read = reader.read_until(b'\n', &mut line) => read,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) if line.len() > MAX_RESPONSE_BYTES => shared.crash(
                generation,
                Error::limit("Python serializer response exceeds its byte budget."),
            ),
            Ok(_) if line.trim_ascii().is_empty() => {}
            Ok(_) => shared.on_line(generation, &line),
        }
    }

    let status = child
        .wait()
        .await
        .map_or_else(|error| error.to_string(), |status| status.to_string());
    let stderr = stderr_tail.await.unwrap_or_default();
    shared.crash(
        generation,
        validation_error(&format!("worker exited ({status}): {}", stderr.trim())),
    );
}

async fn read_tail(mut stderr: ChildStderr) -> String {
    let mut collected = Vec::new();
    let mut chunk = [0_u8; 4096];
    while let Ok(read) = stderr.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        collected.extend_from_slice(&chunk[..read]);
        let excess = collected.len().saturating_sub(MAX_STDERR_BYTES);
        collected.drain(..excess);
    }
    String::from_utf8_lossy(&collected).into_owned()
}

fn tail(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.len().saturating_sub(MAX_STDERR_BYTES)..]
}

fn request_line(id: u64, operation: PythonOperation, payload: &Value) -> String {
    format!(
        "{}\n",
        json!({ "id": id, "op": operation.as_str(), "payload": payload })
    )
}

fn response_outcome(
    operation: PythonOperation,
    mut response: Value,
    max_bytes: usize,
) -> Result<Value> {
    if response.get("ok") != Some(&Value::Bool(true)) {
        let detail = response
            .get("error")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
            .unwrap_or("unknown error");
        return Err(validation_error(detail));
    }
    let result = response
        .get_mut("result")
        .map(Value::take)
        .unwrap_or_default();
    check_result(operation, result, max_bytes)
}

fn check_result(operation: PythonOperation, result: Value, max_bytes: usize) -> Result<Value> {
    if operation != PythonOperation::Unparse {
        return Ok(result);
    }
    let Some(source) = result.as_str() else {
        return Err(Error::failed("Python returned invalid source."));
    };
    if source.len() > max_bytes {
        return Err(Error::limit(
            "Unparsed Python exceeds the source byte budget.",
        ));
    }
    Ok(result)
}

fn received(
    outcome: std::result::Result<Result<Value>, oneshot::error::RecvError>,
) -> Result<Value> {
    outcome.unwrap_or_else(|_| Err(Error::failed("Python serializer worker is not running.")))
}

fn reject_all(state: &mut State, error: &Error) {
    for (_, pending) in state.pending.drain() {
        let _ = pending.reply.send(Err(error.clone()));
    }
}

fn validation_error(detail: &str) -> Error {
    Error::failed(format!("Python AST validation failed: {detail}"))
}

fn disposed_error() -> Error {
    Error::failed("The Python serializer worker was disposed; create a new worker for another run.")
}

fn cancelled(signal: &Signal) -> Error {
    Error::Cancelled {
        message: signal
            .reason()
            .unwrap_or_else(|| "Run cancelled.".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jev_sdk::signal::AbortController;

    fn tree() -> Value {
        json!({ "_type": "Module", "body": [], "type_ignores": [] })
    }

    fn call() -> PythonCall {
        PythonCall::new(&Signal::never())
    }

    fn big_source() -> Value {
        Value::String(
            (0..20_000)
                .map(|index| format!("value_{index} = {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    fn kill(pid: Option<u32>) {
        let pid = pid.unwrap_or_default().to_string();
        let status = std::process::Command::new("kill")
            .args(["-9", &pid])
            .status();
        assert!(status.is_ok_and(|status| status.success()));
    }

    async fn unparse(worker: &PythonWorker) -> Result<Value> {
        worker.run(PythonOperation::Unparse, &tree(), call()).await
    }

    #[test]
    fn worker_and_its_run_future_are_send() {
        fn send<T: Send + Sync>(_: &T) {}
        let worker = PythonWorker::default();
        let payload = tree();
        send(&worker);
        let future = worker.run(PythonOperation::Unparse, &payload, call());
        fn send_future<T: Send>(_: &T) {}
        send_future(&future);
    }

    #[tokio::test]
    async fn one_lazy_worker_serves_all_four_operations_through_one_child() {
        let worker = PythonWorker::default();
        assert_eq!(unparse(&worker).await.ok(), Some(json!("")));
        let source = worker
            .run(PythonOperation::Source, &json!("value = 1\n"), call())
            .await;
        assert!(source.is_ok());
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("main.py"),
            "import os\nfrom os import path\n",
        )
        .unwrap();
        let project = json!({ "root": root.path(), "paths": ["main.py"] });
        assert!(
            worker
                .run(PythonOperation::Project, &project, call())
                .await
                .is_ok()
        );
        let spec = json!({ "source": "def f(x):\n    return y\n", "name": "f", "params": ["x"], "peers": {}, "wantsReturn": true });
        assert_eq!(
            worker
                .run(PythonOperation::Candidate, &spec, call())
                .await
                .ok(),
            Some(json!({ "reason": "undefined", "symbol": "y" }))
        );
        assert_eq!(worker.spawn_count(), 1);
        worker.dispose();
        assert!(!worker.alive());
    }

    #[tokio::test]
    async fn fifty_sequential_renders_reuse_one_child() {
        let worker = PythonWorker::default();
        for _ in 0..50 {
            assert_eq!(unparse(&worker).await.ok(), Some(json!("")));
        }
        assert_eq!(worker.spawn_count(), 1);
    }

    #[tokio::test]
    async fn cancelling_one_request_leaves_a_concurrent_sibling_in_flight() {
        let worker = PythonWorker::default();
        assert!(unparse(&worker).await.is_ok());
        let controller = AbortController::new();
        let cancel_call = PythonCall::new(&controller.signal());
        let payload = tree();
        let (cancelled, sibling, ()) = tokio::join!(
            worker.run(PythonOperation::Unparse, &payload, cancel_call),
            unparse(&worker),
            async { controller.abort("Cancelled") },
        );
        assert_eq!(
            cancelled.err().map(|error| error.to_string()).as_deref(),
            Some("Cancelled")
        );
        assert_eq!(sibling.ok(), Some(json!("")));
        assert_eq!(worker.spawn_count(), 1);
        assert!(worker.alive());
    }

    #[tokio::test]
    async fn an_already_aborted_request_never_spawns_a_child() {
        let worker = PythonWorker::default();
        let controller = AbortController::new();
        controller.abort("Cancelled");
        let outcome = worker
            .run(
                PythonOperation::Unparse,
                &tree(),
                PythonCall::new(&controller.signal()),
            )
            .await;
        assert!(outcome.is_err_and(|error| error.is_cancelled()));
        assert_eq!(worker.spawn_count(), 0);
    }

    #[tokio::test]
    async fn a_timed_out_request_rejects_every_in_flight_call_and_the_next_call_restarts() {
        let worker = PythonWorker::new(PythonWorkerOptions {
            timeout_ms: 1,
            ..PythonWorkerOptions::default()
        });
        let (first, second) = tokio::join!(unparse(&worker), unparse(&worker));
        for outcome in [first, second] {
            assert!(outcome.is_err_and(|error| {
                error
                    .message()
                    .contains("timed out after 1ms; every in-flight call was rejected")
            }));
        }
        assert!(!worker.alive());
        let restarted = worker
            .run(
                PythonOperation::Unparse,
                &tree(),
                call().with_timeout_ms(10_000),
            )
            .await;
        assert_eq!(restarted.ok(), Some(json!("")));
        assert_eq!(worker.spawn_count(), 2);
    }

    #[tokio::test]
    async fn a_crashed_child_rejects_every_in_flight_call_and_the_next_call_restarts() {
        let worker = PythonWorker::default();
        assert!(unparse(&worker).await.is_ok());
        let pid = worker.child_id();
        let big = big_source();
        let (first, second, ()) = tokio::join!(
            worker.run(PythonOperation::Source, &big, call()),
            worker.run(PythonOperation::Source, &big, call()),
            async { kill(pid) },
        );
        let first = first
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        let second = second
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(first.contains("worker exited") || first.contains("worker stdin failed"));
        assert_eq!(first, second);
        assert!(!worker.alive());
        assert_eq!(unparse(&worker).await.ok(), Some(json!("")));
        assert_eq!(worker.spawn_count(), 2);
    }

    #[tokio::test]
    async fn a_missing_python3_falls_back_to_spawn_per_call() {
        let worker = PythonWorker::new(PythonWorkerOptions {
            program: "python3-does-not-exist-jev".to_owned(),
            ..PythonWorkerOptions::default()
        });
        assert!(
            unparse(&worker)
                .await
                .is_err_and(|error| error.message().contains("python3-does-not-exist-jev"))
        );
        assert!(worker.using_fallback());
        assert_eq!(worker.spawn_count(), 2);
        assert!(unparse(&worker).await.is_err());
        assert_eq!(worker.spawn_count(), 3);
    }

    #[tokio::test]
    async fn repeated_crashes_switch_to_the_spawn_per_call_fallback() {
        let worker = PythonWorker::new(PythonWorkerOptions {
            crash_limit: 1,
            ..PythonWorkerOptions::default()
        });
        assert!(unparse(&worker).await.is_ok());
        let pid = worker.child_id();
        let big = big_source();
        let (crashed, ()) =
            tokio::join!(worker.run(PythonOperation::Source, &big, call()), async {
                kill(pid)
            },);
        assert!(crashed.is_err());
        assert!(worker.using_fallback());
        assert_eq!(unparse(&worker).await.ok(), Some(json!("")));
        assert_eq!(worker.spawn_count(), 2);
        assert!(!worker.alive());
    }

    #[tokio::test]
    async fn concurrent_project_validations_keep_their_own_roots() {
        let worker = PythonWorker::default();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for root in [&first, &second] {
            std::fs::write(
                root.path().join("main.py"),
                "from helper import run\nprint(run())\n",
            )
            .unwrap();
        }
        std::fs::create_dir_all(first.path().join("helper")).unwrap();
        std::fs::write(first.path().join("helper/__init__.py"), "").unwrap();
        std::fs::write(
            first.path().join("helper/run.py"),
            "def run():\n    return 1\n",
        )
        .unwrap();
        let valid_project = json!({ "root": first.path(), "paths": ["main.py", "helper/__init__.py", "helper/run.py"] });
        let invalid_project = json!({ "root": second.path(), "paths": ["main.py"] });

        let (valid, invalid) = tokio::join!(
            worker.run(PythonOperation::Project, &valid_project, call()),
            worker.run(PythonOperation::Project, &invalid_project, call()),
        );
        assert_eq!(valid.ok(), Some(Value::Null));
        let invalid = invalid
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(
            invalid.contains("cannot resolve import helper")
                || invalid.contains("shadows an installed module")
        );
        assert_eq!(worker.spawn_count(), 1);
        let again = worker
            .run(PythonOperation::Project, &valid_project, call())
            .await;
        assert_eq!(again.ok(), Some(Value::Null));
    }

    #[tokio::test]
    async fn disposal_stops_the_child_and_rejects_later_calls() {
        let worker = PythonWorker::default();
        assert!(unparse(&worker).await.is_ok());
        worker.dispose();
        assert!(!worker.alive());
        assert!(
            unparse(&worker)
                .await
                .is_err_and(|error| error.message().contains("disposed"))
        );
    }
}
