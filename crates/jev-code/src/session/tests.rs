use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures_util::future::BoxFuture;
use jev_core::types::DecisionEventData;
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

fn drain_updates(receiver: &ui_channel::Receiver<Update>) -> Vec<Update> {
    receiver.try_iter().collect()
}

fn notes_in(updates: &[Update]) -> String {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Note(text, _) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn notices_in(updates: &[Update]) -> Vec<(&str, bool)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Notice { text, error } => Some((text.as_str(), *error)),
            _ => None,
        })
        .collect()
}

fn metas_in(updates: &[Update]) -> Vec<&SessionMeta> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Meta(meta) => Some(meta),
            _ => None,
        })
        .collect()
}

fn notes(receiver: &ui_channel::Receiver<Update>) -> String {
    notes_in(&drain_updates(receiver))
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
    let startup = drain_updates(&receiver);
    let initial_metas = metas_in(&startup);
    assert_eq!(initial_metas.len(), 1);
    assert_eq!(initial_metas[0].version, env!("CARGO_PKG_VERSION"));
    assert_eq!(initial_metas[0].model, "test");
    assert_eq!(initial_metas[0].permissions, "ask");
    assert_eq!(initial_metas[0].replay, None);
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
    let updates = drain_updates(&receiver);
    let output = notes_in(&updates);
    for expected in [
        "Workspace:",
        "No tasks yet.",
        "No plan recorded yet.",
        "No files generated",
        "/show <path>",
        "hello",
        "world",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert!(!output.contains('\u{1b}'));
    assert!(updates.contains(&Update::Trace(10)));
    let notices = notices_in(&updates);
    assert!(
        notices
            .iter()
            .any(|(text, error)| *error && text.contains("Unknown command")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|(text, error)| *error && text.contains("Error:")),
        "{notices:?}"
    );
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
            Update::Notice {
                text: "Fresh conversation. Files and journals kept.".to_owned(),
                error: false,
            },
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
    let _ = drain_updates(&receiver);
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
    let updates = drain_updates(&receiver);
    assert!(updates.contains(&Update::Paste(true)));
    assert!(updates.contains(&Update::Paste(false)));
    let notices = notices_in(&updates);
    assert!(
        notices.contains(&("Paste discarded.", false)),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|(text, error)| *error && text.contains("32000")),
        "{notices:?}"
    );
    assert!(
        notices.contains(&("Supply a command after !.", true)),
        "{notices:?}"
    );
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
    let _ = drain_updates(&receiver);
    session.cancel();
    let idle_cancel = drain_updates(&receiver);
    assert_eq!(notices_in(&idle_cancel), vec![("No run is active.", true)]);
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
    let active_updates = drain_updates(&receiver);
    let notices = notices_in(&active_updates);
    assert!(
        notices.contains(&("Update queued for the next turn.", false)),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|(text, error)| *error && text.contains("before /clear.")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|(text, error)| *error && text.contains("before running a direct command.")),
        "{notices:?}"
    );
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

#[tokio::test]
async fn meta_updates_on_model_and_permission_changes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (updates, receiver) = ui_channel::channel();
    let mut options =
        HarnessOptions::new(root.path().to_path_buf(), ScriptedProvider::new(Vec::new()));
    options.journal_directory = jev_core::harness::JournalDirectory::Disabled;
    let mut session = Session::new(options, "test".to_owned(), false, true, updates)?;
    let startup = drain_updates(&receiver);
    let startup_metas = metas_in(&startup);
    assert_eq!(startup_metas.len(), 1);
    assert_eq!(startup_metas[0].permissions, "ask (confirm writes)");
    assert_eq!(startup_metas[0].model, "test");

    session.submit("/permissions auto".to_owned()).await;
    let auto_updates = drain_updates(&receiver);
    let auto_metas = metas_in(&auto_updates);
    assert_eq!(auto_metas.len(), 1);
    assert_eq!(auto_metas[0].permissions, "auto");
    assert_eq!(
        notices_in(&auto_updates),
        vec![("Permissions: auto.", false)]
    );

    session.submit("/permissions ask".to_owned()).await;
    let ask_updates = drain_updates(&receiver);
    let ask_metas = metas_in(&ask_updates);
    assert_eq!(ask_metas.len(), 1);
    assert_eq!(ask_metas[0].permissions, "ask (confirm writes)");
    assert_eq!(
        notices_in(&ask_updates),
        vec![("Permissions: ask (confirm writes).", false)]
    );

    let decision = HarnessEvent {
        body: EventBody::Decision(DecisionEventData {
            model: "jev-2".to_owned(),
            ..DecisionEventData::default()
        }),
        run_id: "run-1".to_owned(),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        elapsed_ms: 0,
        turn: 1,
    };
    session.event(decision.clone());
    let first_decision = drain_updates(&receiver);
    let model_metas = metas_in(&first_decision);
    assert_eq!(model_metas.len(), 1);
    assert_eq!(model_metas[0].model, "jev-2");

    session.event(decision);
    let repeat_decision = drain_updates(&receiver);
    assert!(metas_in(&repeat_decision).is_empty());
    Ok(())
}

#[test]
fn detect_git_branch_reads_head_worktree_and_detached() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert_eq!(detect_git_branch(root.path()), None);
    assert_eq!(detect_git_branch(&root.path().join("missing")), None);

    let repo = root.path().join("repo");
    let nested = repo.join("src/nested");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir_all(&nested)?;
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    assert_eq!(detect_git_branch(&repo).as_deref(), Some("main"));
    assert_eq!(detect_git_branch(&nested).as_deref(), Some("main"));

    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/tui\r\n")?;
    assert_eq!(detect_git_branch(&nested).as_deref(), Some("feat/tui"));

    let detached = repo.join("detached");
    std::fs::create_dir_all(detached.join(".git"))?;
    std::fs::write(
        detached.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    )?;
    assert_eq!(detect_git_branch(&detached), None);

    let wt_git = root.path().join("wt-git");
    let worktree = root.path().join("worktree");
    std::fs::create_dir_all(&wt_git)?;
    std::fs::create_dir_all(&worktree)?;
    std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/worktree-branch\n")?;
    std::fs::write(worktree.join(".git"), "gitdir: ../wt-git\n")?;
    assert_eq!(
        detect_git_branch(&worktree).as_deref(),
        Some("worktree-branch")
    );
    Ok(())
}
