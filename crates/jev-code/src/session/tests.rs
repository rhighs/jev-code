use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures_util::future::BoxFuture;
use jev_sdk::ApiError;
use jev_sdk::DecisionProvider;
use jev_sdk::testing;
use jev_sdk::testing::ScriptedProvider;
use serde_json::Value;
use serde_json::json;

use super::*;

fn make_session(
    root: &std::path::Path,
    provider: Arc<dyn DecisionProvider>,
) -> Result<(Session, ui_channel::Receiver<Update>)> {
    let (updates, receiver) = ui_channel::channel();
    let mut options = HarnessOptions::new(root.to_path_buf(), provider);
    options.journal_directory = jev_core::harness::JournalDirectory::Disabled;
    let mut session = Session::new(options, "test".to_owned(), false, false, updates)?;
    session.grace = Duration::ZERO;
    Ok((session, receiver))
}

fn completing() -> Arc<ScriptedProvider> {
    ScriptedProvider::responder(Box::new(|state, questions| {
        let label = if state["completionCheck"] == true {
            "complete"
        } else {
            "finish"
        };
        let answers = questions
            .as_object()
            .ok_or_else(|| ApiError::Config("Expected questions.".to_owned()))?
            .iter()
            .map(|(key, question)| {
                let criteria = question["criteria"]
                    .as_object()
                    .into_iter()
                    .flat_map(|criteria| criteria.keys())
                    .map(|key| (key.as_str(), f64::from(key == label)))
                    .collect::<Vec<_>>();
                (key.clone(), testing::choice_answer(label, &criteria))
            })
            .collect();
        Ok(testing::response(Value::Object(answers)))
    }))
}

async fn drain(session: &mut Session) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), session.wait_active())
        .await
        .map_err(|error| Error::failed(error.to_string()))
}

fn notes(receiver: &ui_channel::Receiver<Update>) -> String {
    receiver
        .try_iter()
        .filter_map(|update| match update {
            Update::Note(text, _) => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn commands_need_no_model_and_show_is_bounded_and_sanitised() -> Result<()> {
    let root = tempfile::tempdir()?;
    tokio::fs::write(root.path().join("hello.txt"), "hello\u{1b}[2J\nworld\n").await?;
    let provider = ScriptedProvider::new(Vec::new());
    let (mut session, receiver) = make_session(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    )?;
    for command in [
        "/status",
        "/help",
        "/history",
        "/plan",
        "/files",
        "/trace",
        "/show hello.txt",
        "/show ../outside",
        "/unknown",
    ] {
        session.submit(command.to_owned()).await;
    }
    let output = notes(&receiver);
    for expected in [
        "Workspace:",
        "No tasks yet.",
        "No plan recorded yet.",
        "No files generated",
        "/show <path>",
        "hello",
        "world",
        "Unknown command",
        "Error:",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert!(!output.contains('\u{1b}'));
    assert_eq!(provider.calls(), 0);
    let preview = (0..400)
        .map(|index| format!("line {index}\n"))
        .collect::<String>();
    tokio::fs::write(root.path().join("long.txt"), preview).await?;
    let preview = session.show("long.txt").await?;
    assert!(preview.contains("Preview truncated"));
    assert!(!preview.contains("line 301"));
    Ok(())
}

#[tokio::test]
async fn paste_followups_history_and_clear() -> Result<()> {
    let root = tempfile::tempdir()?;
    let provider = completing();
    let (mut session, receiver) = make_session(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    )?;
    session.submit("/paste".to_owned()).await;
    session.submit("first line".to_owned()).await;
    session.submit("second line".to_owned()).await;
    assert_eq!(provider.calls(), 0);
    session.submit("/end".to_owned()).await;
    drain(&mut session).await?;
    assert_eq!(session.history[0].prompt, "first line\nsecond line");
    assert_eq!(session.history[0].status, "completed");
    session.submit("follow-up".to_owned()).await;
    drain(&mut session).await?;
    assert_eq!(session.history.len(), 2);
    assert_eq!(provider.calls(), 4);
    assert_eq!(
        session.last_run.as_ref().map(|run| run.status),
        Some(RunStatus::Completed)
    );
    session.submit("/history".to_owned()).await;
    assert!(notes(&receiver).contains("first line second line"));
    assert!(session.transcript.requests > 0);
    session.allowed.insert("bash".to_owned());
    session.submit("/clear".to_owned()).await;
    assert!(session.history.is_empty());
    assert!(session.allowed.is_empty());
    assert!(session.last_run.is_none());
    assert_eq!(session.transcript, Transcript::new());
    let updates: Vec<Update> = receiver.try_iter().collect();
    assert_eq!(
        updates,
        [
            Update::Clear,
            Update::Note(
                "Fresh conversation. Files and journals kept.".to_owned(),
                Tone::Plain
            ),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn paste_interrupts_and_limits_do_not_start_runs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let provider = ScriptedProvider::new(Vec::new());
    let (mut session, receiver) = make_session(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    )?;
    session.submit("/paste".to_owned()).await;
    session.submit("discard".to_owned()).await;
    session.submit("/abort".to_owned()).await;
    session.submit("/paste".to_owned()).await;
    session.submit("x".repeat(32_001)).await;
    assert!(session.paste.is_none());
    session.submit("x".repeat(32_001)).await;
    session.submit("!".to_owned()).await;
    session.interrupt(true);
    assert_eq!(session.closing, None);
    session.interrupt(false);
    assert_eq!(session.closing, Some(130));
    assert_eq!(provider.calls(), 0);
    assert!(notes(&receiver).contains("32000"));
    Ok(())
}

#[tokio::test]
async fn host_shell_bypasses_approval_and_is_shared_with_next_run() -> Result<()> {
    let root = tempfile::tempdir()?;
    let provider = completing();
    let (mut session, _) = make_session(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    )?;
    session.submit("!printf 'host output'".to_owned()).await;
    drain(&mut session).await?;
    assert_eq!(session.history[0].status, "completed");
    assert!(session.pending.is_none());
    assert_eq!(provider.calls(), 0);
    session.submit("next task".to_owned()).await;
    drain(&mut session).await?;
    assert!(serde_json::to_string(&provider.requests())?.contains("host output"));
    Ok(())
}

fn bash_tool() -> Result<Tool> {
    tools::built_in_tools()
        .into_iter()
        .find(|tool| tool.name == "bash")
        .ok_or_else(|| Error::failed("No bash tool."))
}

#[tokio::test]
async fn approval_grace_deny_always_reset_and_close() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut session, _) = make_session(root.path(), ScriptedProvider::new(Vec::new()))?;
    session.grace = APPROVAL_GRACE;
    let (answer, mut response) = oneshot::channel();
    session.permission(
        bash_tool()?,
        serde_json::from_value(json!({"command":"true"}))?,
        Signal::never(),
        answer,
    );
    session.answer(Answer::Allow);
    assert!(response.try_recv().is_err());
    session.grace = Duration::ZERO;
    session.answer(Answer::Deny);
    assert!(
        !response
            .await
            .map_err(|error| Error::failed(error.to_string()))?
    );
    let (answer, response) = oneshot::channel();
    session.permission(bash_tool()?, ToolArgs::new(), Signal::never(), answer);
    session.answer(Answer::Always);
    assert!(
        response
            .await
            .map_err(|error| Error::failed(error.to_string()))?
    );
    let (answer, response) = oneshot::channel();
    session.permission(bash_tool()?, ToolArgs::new(), Signal::never(), answer);
    assert!(
        response
            .await
            .map_err(|error| Error::failed(error.to_string()))?
    );
    session.submit("/permissions ask".to_owned()).await;
    assert!(session.allowed.is_empty());
    let (answer, response) = oneshot::channel();
    session.permission(bash_tool()?, ToolArgs::new(), Signal::never(), answer);
    assert!(session.pending.is_some());
    session.close(0);
    assert!(
        !response
            .await
            .map_err(|error| Error::failed(error.to_string()))?
    );
    Ok(())
}

struct Waiting {
    started: AtomicBool,
}

impl DecisionProvider for Waiting {
    fn decide<'a>(
        &'a self,
        _: &'a Value,
        _: &'a Value,
        signal: &'a Signal,
    ) -> BoxFuture<'a, std::result::Result<Value, ApiError>> {
        Box::pin(async move {
            self.started.store(true, Ordering::SeqCst);
            signal.cancelled().await;
            Err(ApiError::Aborted)
        })
    }
}

#[tokio::test]
async fn queued_updates_cancel_and_exit_wait_for_run_to_stop() -> Result<()> {
    let root = tempfile::tempdir()?;
    let provider = Arc::new(Waiting {
        started: AtomicBool::new(false),
    });
    let (mut session, receiver) = make_session(
        root.path(),
        Arc::clone(&provider) as Arc<dyn DecisionProvider>,
    )?;
    session.submit("task".to_owned()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !provider.started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|error| Error::failed(error.to_string()))?;
    session.submit("update".to_owned()).await;
    session.submit("/clear".to_owned()).await;
    session.submit("!true".to_owned()).await;
    assert!(notes(&receiver).contains("Update queued"));
    session.cancel();
    drain(&mut session).await?;
    assert_eq!(session.history[0].status, "cancelled");
    assert_eq!(session.closing, None);
    session.submit("again".to_owned()).await;
    session.close(0);
    assert!(session.active.is_some());
    drain(&mut session).await?;
    assert_eq!(session.closing, Some(0));
    Ok(())
}

struct Panicking;

impl DecisionProvider for Panicking {
    fn decide<'a>(
        &'a self,
        _: &'a Value,
        _: &'a Value,
        _: &'a Signal,
    ) -> BoxFuture<'a, std::result::Result<Value, ApiError>> {
        Box::pin(async move { panic!("boom") })
    }
}

#[tokio::test]
async fn task_panic_finishes_active_run_without_hanging() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut session, receiver) = make_session(root.path(), Arc::new(Panicking))?;
    session.submit("task".to_owned()).await;
    drain(&mut session).await?;
    assert!(session.active.is_none());
    assert_eq!(session.history[0].status, "error");
    assert!(notes(&receiver).contains("Run task failed"));
    Ok(())
}
