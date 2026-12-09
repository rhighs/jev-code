use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc as ui_channel;
use std::time::Duration;
use std::time::Instant;

use indexmap::IndexSet;
use jev_core::harness::Harness;
use jev_core::harness::HarnessOptions;
use jev_core::terminal_style;
use jev_core::timing;
use jev_core::tools;
use jev_core::transcript;
use jev_core::transcript::SessionEvent;
use jev_core::transcript::Tone;
use jev_core::transcript::Transcript;
use jev_core::types::EventBody;
use jev_core::types::HarnessEvent;
use jev_core::types::RunResult;
use jev_core::types::RunStatus;
use jev_core::types::Tool;
use jev_core::types::ToolArgs;
use jev_core::types::ToolOutputData;
use jev_core::types::ToolRecord;
use jev_core::workspace;
use jev_sdk::AbortController;
use jev_sdk::Error;
use jev_sdk::Result;
use jev_sdk::Signal;
use jev_tui::app;
use jev_tui::app::Command;
use jev_tui::app::SessionMeta;
use jev_tui::app::Update;
use jev_tui::approval::Answer;
use jev_tui::terminal::ScreenMode;
use jev_tui::theme::Theme;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

const HELP: &str =
    "Type a task or a follow-up. During a run, new text updates the task at the next turn.
  /help                  Show these commands
  /status                Show current activity and the last run
  /plan                  Show the latest plan
  /history               Show recent tasks and their outcomes
  /files                 List files written or edited in this session
  /show <path>           View a file with line numbers without a model request
  /trace [n]             List the last n decisions with their alternatives
  /clear                 Start a fresh conversation (keeps files and journals)
  /cancel                Cancel the current run and stay in the session
  /permissions ask|auto  Confirm agent shell commands, or allow them automatically
  /paste                 Enter a multiline task; /end submits, /abort discards
  /exit                  Cancel current work and exit
  !<bash command>        Run your command directly and share its result with Jev
Ctrl-C cancels current work; at an empty idle prompt it exits. Tab completes commands.";

const INPUT_LIMIT: usize = 32_000;

const HISTORY_LIMIT: usize = 20;

const APPROVAL_GRACE: Duration = Duration::from_millis(300);

struct Entry {
    prompt: String,
    status: String,
    duration_ms: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Agent,
    Shell,
}

struct Active {
    controller: AbortController,
    kind: Kind,
    started: Instant,
    task: tokio::task::JoinHandle<Result<Outcome>>,
}

struct Pending {
    tool: String,
    since: Instant,
    answer: oneshot::Sender<bool>,
}

enum Outcome {
    Agent(Box<RunResult>),
    Shell(RunStatus),
}

struct PermissionRequest {
    tool: Tool,
    args: ToolArgs,
    signal: Signal,
    answer: oneshot::Sender<bool>,
}

enum Message {
    Event(Box<HarnessEvent>),
    Permission(Box<PermissionRequest>),
}

struct Session {
    harness: Arc<Harness>,
    workspace: PathBuf,
    allow_outside: bool,
    model: String,
    plan: String,
    transcript: Transcript,
    auto: bool,
    confirm_writes: bool,
    allowed: IndexSet<String>,
    history: VecDeque<Entry>,
    last_run: Option<RunResult>,
    paste: Option<Vec<String>>,
    active: Option<Active>,
    pending: Option<Pending>,
    closing: Option<u8>,
    updates: ui_channel::Sender<Update>,
    sender: mpsc::UnboundedSender<Message>,
    messages: mpsc::UnboundedReceiver<Message>,
    grace: Duration,
}

impl Session {
    fn new(
        mut options: HarnessOptions,
        model: String,
        yes: bool,
        confirm_writes: bool,
        updates: ui_channel::Sender<Update>,
    ) -> Result<Self> {
        let (sender, messages) = mpsc::unbounded_channel();
        let events = sender.clone();
        let hook = options.on_event.take();
        options.on_event = Some(Arc::new(move |event| {
            let events = events.clone();
            let hook = hook.clone();
            Box::pin(async move {
                events
                    .send(Message::Event(Box::new(event.clone())))
                    .map_err(|_| Error::failed("Session closed."))?;
                if let Some(hook) = hook {
                    hook(event).await?;
                }
                Ok(())
            })
        }));
        let permissions = sender.clone();
        options.authorize = Some(Arc::new(move |tool, args, signal| {
            let permissions = permissions.clone();
            Box::pin(async move {
                let (answer, response) = oneshot::channel();
                permissions
                    .send(Message::Permission(Box::new(PermissionRequest {
                        tool,
                        args,
                        signal: signal.clone(),
                        answer,
                    })))
                    .map_err(|_| Error::failed("Session closed."))?;
                tokio::select! {
                    _ = signal.cancelled() => Ok(false),
                    result = response => Ok(result.unwrap_or(false)),
                }
            })
        }));

        let workspace = options.workspace.clone();
        let allow_outside = options.allow_outside_workspace;
        let session = Self {
            harness: Arc::new(Harness::new(options)?),
            workspace,
            allow_outside,
            model,
            plan: String::new(),
            transcript: Transcript::new(),
            auto: yes,
            confirm_writes,
            allowed: IndexSet::new(),
            history: VecDeque::new(),
            last_run: None,
            paste: None,
            active: None,
            pending: None,
            closing: None,
            updates,
            sender,
            messages,
            grace: APPROVAL_GRACE,
        };
        session.send(Update::Meta(session.meta()));
        session.refresh();
        Ok(session)
    }

    fn send(&self, update: Update) {
        let _ = self.updates.send(update);
    }

    fn note(&self, text: impl Into<String>, tone: Tone) {
        self.send(Update::Note(text.into(), tone));
    }

    fn notice(&self, text: impl Into<String>, error: bool) {
        self.send(Update::Notice {
            text: text.into(),
            error,
        });
    }

    fn mode(&self) -> &'static str {
        if self.auto {
            "auto"
        } else if self.confirm_writes {
            "ask (confirm writes)"
        } else {
            "ask"
        }
    }

    fn meta(&self) -> SessionMeta {
        SessionMeta {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            model: self.model.clone(),
            workspace: self.workspace.display().to_string(),
            branch: detect_git_branch(&self.workspace),
            permissions: self.mode().to_owned(),
            replay: None,
        }
    }

    fn refresh(&self) {
        self.send(Update::Running(self.active.is_some()));
        self.send(Update::Paste(self.paste.is_some()));
    }

    fn permissions(&self) -> String {
        let mut text = format!("Permissions: {}", self.mode());
        if !self.allowed.is_empty() {
            let _ = write!(
                text,
                " - always: {}",
                self.allowed
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        text
    }

    fn apply_session(&mut self, event: SessionEvent) {
        self.transcript.apply_session(&event);
        self.send(Update::Session(event));
    }

    fn event(&mut self, event: HarnessEvent) {
        match &event.body {
            EventBody::Decision(data) => {
                if !data.model.is_empty() && self.model != data.model {
                    self.model.clone_from(&data.model);
                    self.send(Update::Meta(self.meta()));
                }
            }
            EventBody::ToolEnd(record) => {
                if let Some(plan) = record
                    .result
                    .data
                    .as_ref()
                    .and_then(|data| data.get("plan"))
                    .and_then(serde_json::Value::as_str)
                {
                    self.plan = plan.to_owned();
                }
            }
            _ => {}
        }
        self.transcript.apply(&event);
        self.send(Update::Harness(Box::new(event)));
    }

    fn permission(
        &mut self,
        tool: Tool,
        args: ToolArgs,
        signal: Signal,
        answer: oneshot::Sender<bool>,
    ) {
        if signal.aborted() || self.closing.is_some() {
            let _ = answer.send(false);
            return;
        }
        if self.auto
            || self.allowed.contains(&tool.name)
            || tools::auto_approved(&tool, Some(self.confirm_writes))
        {
            let _ = answer.send(true);
            return;
        }

        self.apply_session(SessionEvent::Permission {
            tool: tool.name.clone(),
            args,
        });
        self.pending = Some(Pending {
            tool: tool.name,
            since: Instant::now(),
            answer,
        });
    }

    fn settle(&mut self, allowed: bool) {
        if let Some(pending) = self.pending.take() {
            self.apply_session(SessionEvent::PermissionResult {
                tool: pending.tool,
                allowed,
            });
            let _ = pending.answer.send(allowed);
        }
    }

    fn answer(&mut self, answer: Answer) {
        let Some(pending) = &self.pending else {
            return;
        };
        if pending.since.elapsed() < self.grace {
            return;
        }
        if answer == Answer::Always {
            self.allowed.insert(pending.tool.clone());
        }
        self.settle(answer != Answer::Deny);
    }

    fn cancel(&mut self) {
        if let Some(active) = &self.active {
            active.controller.abort("Cancelled by user.");
            self.settle(false);
        } else {
            self.notice("No run is active.", true);
        }
    }

    fn close(&mut self, code: u8) {
        if self.closing.is_some() {
            return;
        }
        self.closing = Some(code);
        if let Some(active) = &self.active {
            active.controller.abort("Session closed.");
        }
        self.settle(false);
    }

    fn interrupt(&mut self, has_text: bool) {
        if self.active.is_some() {
            self.cancel();
        } else if self.paste.is_some() || has_text {
            self.paste = None;
            self.refresh();
        } else {
            self.close(130);
        }
    }

    fn execute(&mut self, prompt: String, kind: Kind) {
        self.history.push_back(Entry {
            prompt: prompt.clone(),
            status: "working".to_owned(),
            duration_ms: None,
        });
        if self.history.len() > HISTORY_LIMIT {
            self.history.pop_front();
        }
        let controller = AbortController::new();
        let signal = controller.signal();
        let files = std::mem::take(&mut self.transcript.files);
        self.transcript = Transcript {
            files,
            ..Transcript::default()
        };
        self.send(Update::StartRun);

        let harness = Arc::clone(&self.harness);
        let sender = self.sender.clone();
        let workspace = self.workspace.clone();
        if kind == Kind::Shell {
            self.apply_session(SessionEvent::HostCommand {
                command: prompt.clone(),
            });
        }
        let task = tokio::spawn(async move {
            if kind == Kind::Agent {
                harness
                    .run(&prompt, Some(&signal))
                    .await
                    .map(|result| Outcome::Agent(Box::new(result)))
            } else {
                run_shell(prompt, workspace, harness, &signal, sender)
                    .await
                    .map(Outcome::Shell)
            }
        });
        self.active = Some(Active {
            controller,
            kind,
            started: Instant::now(),
            task,
        });
        self.refresh();
    }

    fn task_done(&mut self, joined: std::result::Result<Result<Outcome>, tokio::task::JoinError>) {
        while let Ok(message) = self.messages.try_recv() {
            self.message(message);
        }
        let result = match joined {
            Ok(result) => result,
            Err(error) => Err(Error::failed(format!("Run task failed: {error}"))),
        };
        self.finish(result);
    }

    async fn wait_active(&mut self) {
        while self.active.is_some() {
            tokio::select! {
                Some(message) = self.messages.recv() => self.message(message),
                joined = join_active(&mut self.active) => self.task_done(joined),
            }
        }
    }

    fn finish(&mut self, result: Result<Outcome>) {
        let Some(active) = self.active.take() else {
            return;
        };
        self.settle(false);
        let duration_ms = millis(active.started);
        let (status, duration_ms) = match result {
            Ok(Outcome::Agent(result)) => {
                let status = result.status;
                let duration_ms = result.duration_ms;
                self.last_run = Some(*result);
                (status, duration_ms)
            }
            Ok(Outcome::Shell(status)) => (status, duration_ms),
            Err(error) => {
                let status = if active.controller.aborted() {
                    RunStatus::Cancelled
                } else {
                    RunStatus::Error
                };
                self.note(format!("{}: {error}", status.as_str()), Tone::Warning);
                (status, duration_ms)
            }
        };
        if let Some(entry) = self.history.back_mut() {
            entry.status = status.as_str().to_owned();
            entry.duration_ms = Some(duration_ms);
        }
        self.refresh();
    }

    fn message(&mut self, message: Message) {
        match message {
            Message::Event(event) => self.event(*event),
            Message::Permission(request) => {
                self.permission(request.tool, request.args, request.signal, request.answer)
            }
        }
    }

    async fn submit(&mut self, line: String) {
        if self.closing.is_some() {
            return;
        }
        let text = line.trim();
        if let Some(paste) = &mut self.paste {
            if text == "/end" {
                let prompt = paste.join("\n");
                self.paste = None;
                self.refresh();
                self.submit_task(prompt).await;
            } else if text == "/abort" {
                self.paste = None;
                self.notice("Paste discarded.", false);
                self.refresh();
            } else {
                paste.push(line);
                if paste
                    .iter()
                    .map(|line| line.encode_utf16().count())
                    .sum::<usize>()
                    + paste.len().saturating_sub(1)
                    > INPUT_LIMIT
                {
                    self.paste = None;
                    self.notice("Paste exceeds 32000 characters; discarded.", true);
                    self.refresh();
                }
            }
            return;
        }
        self.submit_task(line).await;
    }

    async fn submit_task(&mut self, line: String) {
        let text = line.trim();
        if text.is_empty() {
            return;
        }
        if text.starts_with('/') {
            self.command(text).await;
            return;
        }
        if let Some(active) = &self.active {
            if active.kind == Kind::Shell {
                self.notice(
                    "A direct command is running. Use /cancel, then submit a task.",
                    true,
                );
            } else if text.starts_with('!') {
                self.notice(
                    "Wait for the agent, or /cancel before running a direct command.",
                    true,
                );
            } else if text.encode_utf16().count() > INPUT_LIMIT {
                self.notice("Update exceeds 32000 characters.", true);
            } else {
                match self.harness.enqueue(text) {
                    Ok(()) => self.notice("Update queued for the next turn.", false),
                    Err(error) => self.notice(format!("Error: {error}"), true),
                }
            }
            return;
        }

        let (kind, prompt) = text
            .strip_prefix('!')
            .map_or((Kind::Agent, text), |command| (Kind::Shell, command.trim()));
        if prompt.is_empty() {
            self.notice("Supply a command after !.", true);
        } else if prompt.encode_utf16().count() > INPUT_LIMIT {
            self.notice("Task exceeds 32000 characters.", true);
        } else {
            self.execute(prompt.to_owned(), kind);
        }
    }

    fn status(&self) -> String {
        let phase = self.active.as_ref().map_or_else(
            || "ready".to_owned(),
            |active| {
                self.transcript.live.as_ref().map_or_else(
                    || {
                        if active.kind == Kind::Shell {
                            "bash".to_owned()
                        } else {
                            "deciding".to_owned()
                        }
                    },
                    transcript::live_phase,
                )
            },
        );
        let elapsed = self.active.as_ref().map_or_else(String::new, |active| {
            format!(
                " - {} elapsed",
                timing::format_duration(millis(active.started))
            )
        });
        let mut text = format!(
            "Workspace: {}\nModel: {}\n{}\nActivity: {phase}{elapsed}\nCurrent turn: {} - {} decisions answered",
            self.workspace.display(),
            self.model,
            self.permissions(),
            self.transcript.turn,
            self.transcript.requests
        );
        if let Some(last) = &self.last_run {
            let _ = write!(
                text,
                "\nLast run: {} - {} - {}",
                last.status.as_str(),
                timing::format_duration(last.duration_ms),
                last.id
            );
        }
        text
    }

    async fn command(&mut self, text: &str) {
        let mut words = text.split_whitespace();
        let command = words.next().unwrap_or_default();
        let args: Vec<_> = words.collect();
        match command {
            "/help" => self.note(HELP, Tone::Plain),
            "/exit" => self.close(0),
            "/cancel" => self.cancel(),
            "/status" => self.note(self.status(), Tone::Plain),
            "/plan" => self.note(
                if self.plan.is_empty() {
                    "No plan recorded yet."
                } else {
                    &self.plan
                },
                Tone::Plain,
            ),
            "/history" => {
                let history = self
                    .history
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        let prompt: String =
                            entry.prompt.replace('\n', " ").chars().take(200).collect();
                        let duration = entry.duration_ms.map_or_else(String::new, |ms| {
                            format!(" - {}", timing::format_duration(ms))
                        });
                        format!("{}. [{}] {prompt}{duration}", index + 1, entry.status)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.note(
                    if history.is_empty() {
                        "No tasks yet."
                    } else {
                        &history
                    },
                    Tone::Plain,
                );
            }
            "/files" => {
                let files = self
                    .transcript
                    .files
                    .iter()
                    .map(|path| format!("  {path}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.note(
                    if files.is_empty() {
                        "No files generated in this session yet."
                    } else {
                        &files
                    },
                    Tone::Plain,
                );
            }
            "/show" => match self.show(text[command.len()..].trim()).await {
                Ok(preview) => self.note(preview, Tone::Plain),
                Err(error) => self.notice(format!("Error: {error}"), true),
            },
            "/clear" if self.active.is_some() => {
                self.notice("Use /cancel and wait for it to stop before /clear.", true)
            }
            "/clear" => match self.harness.reset() {
                Ok(()) => {
                    self.history.clear();
                    self.plan.clear();
                    self.last_run = None;
                    self.allowed.clear();
                    self.transcript = Transcript::new();
                    self.send(Update::Clear);
                    self.notice("Fresh conversation. Files and journals kept.", false);
                }
                Err(error) => self.notice(format!("Error: {error}"), true),
            },
            "/permissions" => match args.as_slice() {
                [] => self.notice(
                    format!(
                        "{}. Use /permissions ask or /permissions auto.",
                        self.permissions()
                    ),
                    false,
                ),
                [mode @ ("ask" | "auto")] => {
                    self.auto = *mode == "auto";
                    if !self.auto {
                        self.allowed.clear();
                    }
                    self.send(Update::Meta(self.meta()));
                    self.notice(format!("{}.", self.permissions()), false);
                    self.refresh();
                }
                _ => self.notice("Use /permissions ask or /permissions auto.", true),
            },
            "/paste" => {
                self.paste = Some(Vec::new());
                self.notice(
                    "Paste a multiline task. /end submits; /abort discards.",
                    false,
                );
                self.refresh();
            }
            "/trace" => match args.first().map_or(Ok(10), |value| value.parse::<usize>()) {
                Ok(count) if count > 0 => {
                    self.transcript.trace(count.min(20));
                    self.send(Update::Trace(count.min(20)));
                }
                _ => self.notice("Use /trace [n].", true),
            },
            _ => self.notice(format!("Unknown command {command}. Use /help."), true),
        }
    }

    async fn show(&self, path: &str) -> Result<String> {
        if path.is_empty() {
            return Err(Error::failed("Use /show <path>."));
        }
        let resolved =
            workspace::resolve_workspace_path(&self.workspace, path, self.allow_outside)?;
        let file = tokio::fs::File::open(resolved).await?;
        let mut bytes = Vec::new();
        file.take(64_001).read_to_end(&mut bytes).await?;
        let text =
            terminal_style::sanitise(&String::from_utf8_lossy(&bytes[..bytes.len().min(64_000)]));
        let lines: Vec<_> = text.split('\n').collect();
        let foot = if bytes.len() > 64_000 || lines.len() > 300 {
            "Preview truncated at 64 KB / 300 lines".to_owned()
        } else {
            format!("{} B", bytes.len())
        };
        let body = lines
            .iter()
            .take(300)
            .enumerate()
            .map(|(index, line)| format!("| {:>3}  {line}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(format!("+- {path}\n{body}\n+- {foot}"))
    }
}

pub(crate) fn detect_git_branch(workspace: &Path) -> Option<String> {
    if !workspace.is_dir() {
        return None;
    }
    let root = std::fs::canonicalize(workspace).ok()?;
    for dir in root.ancestors() {
        let dot_git = dir.join(".git");
        let git_dir = if dot_git.is_dir() {
            dot_git
        } else if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let raw = content.lines().next()?.strip_prefix("gitdir:")?.trim();
            if raw.is_empty() {
                return None;
            }
            let path = Path::new(raw);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                dir.join(path)
            }
        } else {
            continue;
        };
        let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
        let branch = head
            .trim()
            .strip_prefix("ref:")?
            .trim()
            .strip_prefix("refs/heads/")?
            .trim();
        return (!branch.is_empty()).then(|| branch.to_owned());
    }
    None
}

fn millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn join_active(
    active: &mut Option<Active>,
) -> std::result::Result<Result<Outcome>, tokio::task::JoinError> {
    match active {
        Some(active) => (&mut active.task).await,
        None => std::future::pending().await,
    }
}

fn host_event(body: EventBody, started: Instant) -> HarnessEvent {
    HarnessEvent {
        body,
        run_id: "host".to_owned(),
        timestamp: timing::utc_now_rfc3339(),
        elapsed_ms: millis(started),
        turn: 0,
    }
}

async fn run_shell(
    command: String,
    workspace: PathBuf,
    harness: Arc<Harness>,
    signal: &Signal,
    sender: mpsc::UnboundedSender<Message>,
) -> Result<RunStatus> {
    let started = Instant::now();
    let output = sender.clone();
    let on_output: jev_core::types::OutputHook = Arc::new(move |stream, text| {
        let output = output.clone();
        Box::pin(async move {
            output
                .send(Message::Event(Box::new(host_event(
                    EventBody::ToolOutput(ToolOutputData { stream, text }),
                    started,
                ))))
                .map_err(|_| Error::failed("Session closed."))
        })
    });
    let result = tools::run_bash(
        &command,
        &workspace,
        600_000,
        signal,
        32_000,
        Some(&on_output),
    )
    .await?;
    let cancelled = result
        .data
        .as_ref()
        .and_then(|data| data.get("cancelled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let status = if cancelled {
        RunStatus::Cancelled
    } else if result.ok {
        RunStatus::Completed
    } else {
        RunStatus::Error
    };
    let record = ToolRecord {
        turn: 0,
        tool: "bash".to_owned(),
        args: serde_json::from_value(serde_json::json!({"command": command, "cwd": workspace}))?,
        result,
        repair: None,
    };
    sender
        .send(Message::Event(Box::new(host_event(
            EventBody::ToolEnd(record.clone()),
            started,
        ))))
        .map_err(|_| Error::failed("Session closed."))?;
    harness.observe(record)?;
    Ok(status)
}

pub async fn run(
    options: HarnessOptions,
    model: String,
    initial_prompt: String,
    yes: bool,
    confirm_writes: bool,
    theme: Theme,
    mode: ScreenMode,
) -> Result<u8> {
    let (updates, receiver) = ui_channel::channel();
    let (commands, input) = ui_channel::channel();
    let mut session = Session::new(options, model, yes, confirm_writes, updates)?;
    let mut ui = tokio::task::spawn_blocking(move || app::run(theme, mode, receiver, commands));
    session.submit(initial_prompt).await;
    let mut poll = tokio::time::interval(Duration::from_millis(20));

    loop {
        if session.closing.is_some() && session.active.is_none() {
            session.send(Update::Close);
            ui.await
                .map_err(|error| Error::failed(error.to_string()))??;
            return Ok(session.closing.unwrap_or(0));
        }
        tokio::select! {
            result = &mut ui => {
                session.close(0);
                session.wait_active().await;
                result.map_err(|error| Error::failed(error.to_string()))??;
                return Ok(session.closing.unwrap_or(0));
            }
            Some(message) = session.messages.recv() => session.message(message),
            joined = join_active(&mut session.active) => session.task_done(joined),
            _ = poll.tick() => {
                while let Ok(command) = input.try_recv() {
                    match command {
                        Command::Submit(line) => session.submit(line).await,
                        Command::Answer(answer) => session.answer(answer),
                        Command::Interrupt { draft } => session.interrupt(draft),
                        Command::Exit => session.close(0),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
