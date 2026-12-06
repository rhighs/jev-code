use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use jev_core::tools;
use jev_core::types::{Result, ToolArgs, ToolContext, ToolResult};
use jev_core::workspace;
use jev_sdk::Signal;
use serde_json::json;

fn context(root: &std::path::Path) -> ToolContext {
    let root = root.to_path_buf();
    let resolver_root = root.clone();
    ToolContext::new(
        root,
        Signal::never(),
        Arc::new(move |path| workspace::resolve_workspace_path(&resolver_root, path, false)),
    )
}

async fn execute(name: &str, args: serde_json::Value, context: &ToolContext) -> Result<ToolResult> {
    let tool = tools::built_in_tools()
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| jev_sdk::Error::failed(format!("Missing tool: {name}")))?;
    let args: ToolArgs = serde_json::from_value(args)?;
    tool.execute(&args, context).await
}

#[tokio::test]
async fn file_tools_preserve_unicode_empty_contents_permissions_and_byte_offsets() -> Result<()> {
    let root = tempfile::tempdir()?;
    let context = context(root.path());
    let content = "hello \u{1f30d}\n";
    let written = execute(
        "write_file",
        json!({"path":"nested/a.txt", "content":content}),
        &context,
    )
    .await?;
    assert_eq!(written.output, "Wrote 11 bytes to nested/a.txt.");
    assert_eq!(
        fs::read_to_string(root.path().join("nested/a.txt"))?,
        content
    );
    let part = execute(
        "read_file",
        json!({"path":"nested/a.txt", "offset":0, "limit":5}),
        &context,
    )
    .await?;
    assert_eq!(part.output, "hello");
    assert_eq!(
        part.data,
        serde_json::from_value(
            json!({"offset":0,"bytesRead":5,"totalBytes":11,"nextOffset":5,"truncated":true})
        )
        .ok()
    );
    let split = execute(
        "read_file",
        json!({"path":"nested/a.txt", "offset":6, "limit":1}),
        &context,
    )
    .await?;
    assert_eq!(split.output, "\u{fffd}");
    let negative_zero = execute(
        "read_file",
        json!({"path":"nested/a.txt","offset":-0.0,"limit":5}),
        &context,
    )
    .await?;
    assert_eq!(negative_zero.output, "hello");
    fs::set_permissions(
        root.path().join("nested/a.txt"),
        fs::Permissions::from_mode(0o755),
    )?;
    execute(
        "write_file",
        json!({"path":"nested/a.txt", "content":""}),
        &context,
    )
    .await?;
    assert_eq!(
        fs::metadata(root.path().join("nested/a.txt"))?
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(root.path().join("nested/a.txt"))?, "");
    assert_eq!(fs::read_dir(root.path().join("nested"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn edits_require_exactly_one_nonempty_match() -> Result<()> {
    let root = tempfile::tempdir()?;
    let context = context(root.path());
    fs::write(root.path().join("a.txt"), "foo foo")?;
    for old in ["foo", "missing", ""] {
        let error = execute(
            "edit_file",
            json!({"path":"a.txt","old_text":old,"new_text":"bar"}),
            &context,
        )
        .await;
        assert!(error.is_err_and(|error| error.message().contains("exactly once")));
        assert_eq!(fs::read_to_string(root.path().join("a.txt"))?, "foo foo");
    }
    fs::write(root.path().join("a.txt"), "aaa")?;
    assert!(
        execute(
            "edit_file",
            json!({"path":"a.txt","old_text":"aa","new_text":"x"}),
            &context
        )
        .await
        .is_err()
    );
    execute(
        "edit_file",
        json!({"path":"a.txt","old_text":"aaa","new_text":""}),
        &context,
    )
    .await?;
    assert_eq!(fs::read_to_string(root.path().join("a.txt"))?, "");
    Ok(())
}

#[tokio::test]
async fn cancelled_and_unstageable_writes_preserve_existing_files_and_remove_temps() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("a.txt");
    fs::write(&path, "original")?;
    let controller = jev_sdk::AbortController::new();
    controller.abort("stop");
    assert!(
        tools::atomic_write(&path, "replacement", &controller.signal())
            .await
            .is_err()
    );
    fs::create_dir(root.path().join("directory"))?;
    let entries = vec![
        (path.clone(), "new".to_owned()),
        (root.path().join("directory"), "no".to_owned()),
    ];
    assert!(
        tools::atomic_write_all(&entries, &Signal::never())
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(path)?, "original");
    assert_eq!(fs::read_dir(root.path())?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn list_plan_and_argument_validation_follow_the_tool_contract() -> Result<()> {
    let root = tempfile::tempdir()?;
    let context = context(root.path());
    fs::write(root.path().join("a.txt"), "text")?;
    fs::create_dir(root.path().join("node_modules"))?;
    fs::write(root.path().join("node_modules/x.js"), "ignored")?;
    let listed = execute("list_files", json!({"path":"."}), &context).await?;
    assert_eq!(listed.output, "a.txt");
    let plan = execute("set_plan", json!({"plan":"Done"}), &context).await?;
    assert_eq!(plan.output, "Done");
    assert_eq!(
        plan.data.as_ref().and_then(|data| data.get("plan")),
        Some(&json!("Done"))
    );
    for args in [
        json!({"path":4}),
        json!({"path":"a.txt","limit":0}),
        json!({"path":"a.txt","offset":-1}),
        json!({"path":"a.txt","limit":1.5}),
        json!({"path":"a.txt","offset":""}),
        json!({"path":"../escape"}),
    ] {
        assert!(execute("read_file", args, &context).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn write_files_validates_before_writing_and_rejects_aliases() -> Result<()> {
    let root = tempfile::tempdir()?;
    let context = context(root.path());
    fs::write(root.path().join("main.py"), "original\n")?;
    for manifest in [
        json!({"main.py":"print(\n", "ok.py":"x = 1\n"}),
        json!({"main.py":"from pkg.missing import f\n", "pkg/__init__.py":""}),
        json!({"main.py":"from pkg.mod import missing\n", "pkg/__init__.py":"", "pkg/mod.py":"x = 1\n"}),
        json!({"main.py":"from random.core import x\n", "random/__init__.py":"", "random/core.py":"x = 1\n"}),
        json!({"../evil.py":"print("}),
        json!({"a-b/x.py":""}),
        json!([1, 2]),
    ] {
        assert!(
            execute(
                "write_files",
                json!({"files":manifest.to_string()}),
                &context
            )
            .await
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(root.path().join("main.py"))?,
            "original\n"
        );
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
    }
    let manifest = json!({"main.py":"from pkg.mod import f\nprint(f())\n", "pkg/__init__.py":"", "pkg/mod.py":"def f():\n    return 1\n"});
    let written = execute(
        "write_files",
        json!({"files":manifest.to_string()}),
        &context,
    )
    .await?;
    assert!(written.ok);
    assert!(written.output.contains("pkg/mod.py"));
    assert_eq!(
        fs::read_to_string(root.path().join("pkg/mod.py"))?,
        "def f():\n    return 1\n"
    );
    std::os::unix::fs::symlink("mod.py", root.path().join("pkg/alias.py"))?;
    let aliased = json!({"main.py":"print(\n", "pkg/mod.py":"", "pkg/alias.py":""});
    let error = execute(
        "write_files",
        json!({"files":aliased.to_string()}),
        &context,
    )
    .await;
    assert!(error.is_err_and(|error| error.message().contains("resolve to the same file")));
    context.run_context.dispose();
    Ok(())
}

#[tokio::test]
async fn bash_executes_pipelines_records_stderr_and_counts_all_output_bytes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let signal = Signal::never();
    let pipeline = tools::run_bash(
        "printf 'alpha\nbeta\n' | wc -l",
        root.path(),
        1000,
        &signal,
        32_000,
        None,
    )
    .await?;
    assert!(pipeline.ok);
    assert_eq!(pipeline.output.trim(), "2");
    let failure = tools::run_bash(
        "printf broken >&2; exit 7",
        root.path(),
        1000,
        &signal,
        32_000,
        None,
    )
    .await?;
    assert!(!failure.ok);
    assert_eq!(failure.output, "stderr:\nbroken");
    let data = failure
        .data
        .ok_or_else(|| jev_sdk::Error::failed("Missing Bash metadata"))?;
    assert_eq!(data["exitCode"], 7);
    assert_eq!(data["signal"], serde_json::Value::Null);
    assert_eq!(data["stdoutBytes"], 0);
    assert_eq!(data["stderrBytes"], 6);
    let flood = tools::run_bash(
        "head -c 100000 /dev/zero | tr '\\0' x; head -c 100000 /dev/zero | tr '\\0' y >&2",
        root.path(),
        3000,
        &signal,
        100,
        None,
    )
    .await?;
    assert!(flood.ok);
    let data = flood
        .data
        .ok_or_else(|| jev_sdk::Error::failed("Missing Bash metadata"))?;
    assert_eq!(data["truncated"], true);
    assert_eq!(data["stdoutBytes"], 100_000);
    assert_eq!(data["stderrBytes"], 100_000);
    assert_eq!(
        flood.output,
        format!(
            "{}\nstderr:\n{}\n[output truncated]",
            "x".repeat(100),
            "y".repeat(100)
        )
    );
    Ok(())
}

#[tokio::test]
async fn bash_timeout_kills_term_resistant_children() -> Result<()> {
    let root = tempfile::tempdir()?;
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tools::run_bash(
            "trap '' TERM; sleep 30",
            root.path(),
            30,
            &Signal::never(),
            32_000,
            None,
        ),
    )
    .await
    .map_err(|error| jev_sdk::Error::failed(error.to_string()))??;
    assert!(!result.ok);
    assert_eq!(result.output, "Timed out after 30ms.");
    let data = result
        .data
        .ok_or_else(|| jev_sdk::Error::failed("Missing Bash metadata"))?;
    assert_eq!(data["timedOut"], true);
    assert_eq!(data["cancelled"], false);
    assert_eq!(data["exitCode"], serde_json::Value::Null);
    assert_eq!(data["signal"], "SIGKILL");
    assert!(started.elapsed() < std::time::Duration::from_millis(2500));
    Ok(())
}

#[tokio::test]
async fn bash_cancellation_returns_a_failed_result_promptly() -> Result<()> {
    let root = tempfile::tempdir()?;
    let controller = jev_sdk::AbortController::new();
    let cancel = async {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        controller.abort("stop");
    };
    let signal = controller.signal();
    let (result, ()) = tokio::join!(
        tools::run_bash("sleep 30", root.path(), 10_000, &signal, 32_000, None),
        cancel
    );
    let result = result?;
    assert!(!result.ok);
    assert_eq!(result.output, "Cancelled.");
    let data = result
        .data
        .ok_or_else(|| jev_sdk::Error::failed("Missing Bash metadata"))?;
    assert_eq!(data["cancelled"], true);
    assert_eq!(data["timedOut"], false);
    Ok(())
}

#[tokio::test]
async fn bash_callback_failures_stop_commands_and_callbacks_are_serialized() -> Result<()> {
    let root = tempfile::tempdir()?;
    let failing: jev_core::types::OutputHook =
        Arc::new(|_, _| Box::pin(async { Err(jev_sdk::Error::failed("Output consumer failed.")) }));
    let started = std::time::Instant::now();
    let result = tools::run_bash(
        "printf 'output\n'; sleep 30",
        root.path(),
        1000,
        &Signal::never(),
        100,
        Some(&failing),
    )
    .await;
    assert!(result.is_err_and(|error| error.message() == "Output consumer failed."));
    assert!(started.elapsed() < std::time::Duration::from_millis(2500));
    let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback: jev_core::types::OutputHook = {
        let chunks = Arc::clone(&chunks);
        let active = Arc::clone(&active);
        Arc::new(move |stream, text| {
            let chunks = Arc::clone(&chunks);
            let active = Arc::clone(&active);
            Box::pin(async move {
                assert!(!active.swap(true, std::sync::atomic::Ordering::SeqCst));
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                chunks
                    .lock()
                    .map_err(|error| jev_sdk::Error::failed(error.to_string()))?
                    .push((stream, text));
                active.store(false, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        })
    };
    let result = tools::run_bash(
        "printf '\\360\\237'; sleep .02; printf '\\214\\215'; printf 'err' >&2",
        root.path(),
        1000,
        &Signal::never(),
        32_000,
        Some(&callback),
    )
    .await?;
    assert!(result.ok);
    let chunks = chunks
        .lock()
        .map_err(|error| jev_sdk::Error::failed(error.to_string()))?;
    let stdout: String = chunks
        .iter()
        .filter(|(stream, _)| *stream == jev_core::types::Stream::Stdout)
        .map(|(_, text)| text.as_str())
        .collect();
    let stderr: String = chunks
        .iter()
        .filter(|(stream, _)| *stream == jev_core::types::Stream::Stderr)
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(stdout, "\u{1f30d}");
    assert_eq!(stderr, "err");
    assert!(!active.load(std::sync::atomic::Ordering::SeqCst));
    Ok(())
}

#[tokio::test]
async fn bash_validation_and_tool_path_policy_run_before_spawn() -> Result<()> {
    let root = tempfile::tempdir()?;
    let signal = Signal::never();
    for (command, timeout, limit) in [
        ("", 1000, 100),
        ("bad\0command", 1000, 100),
        ("true", 0, 100),
        ("true", 600_001, 100),
        ("true", 1000, 0),
    ] {
        assert!(
            tools::run_bash(command, root.path(), timeout, &signal, limit, None)
                .await
                .is_err()
        );
    }
    let controller = jev_sdk::AbortController::new();
    controller.abort("stop");
    assert!(
        tools::run_bash(
            "touch should-not-exist",
            root.path(),
            1000,
            &controller.signal(),
            100,
            None
        )
        .await
        .is_err()
    );
    assert!(!root.path().join("should-not-exist").exists());
    let context = context(root.path());
    assert!(
        execute("bash", json!({"command":"true","cwd":"../"}), &context)
            .await
            .is_err()
    );
    assert!(
        execute(
            "bash",
            json!({"command":"true","cwd":".","timeout_ms":""}),
            &context
        )
        .await
        .is_err()
    );
    let result = execute("bash", json!({"command":"printf done","cwd":"."}), &context).await?;
    assert_eq!(result.output, "done");
    assert!(result.ok);
    Ok(())
}

#[tokio::test]
async fn bash_strips_credentials_in_an_isolated_process() -> Result<()> {
    const CHILD: &str = "JEV_TOOLS_CREDENTIAL_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "bash_strips_credentials_in_an_isolated_process",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TYPESAFE_API_KEY", "current-secret")
            .env("JEV_GENERATION_API_KEY", "legacy-secret")
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    assert_eq!(
        std::env::var("TYPESAFE_API_KEY").ok().as_deref(),
        Some("current-secret")
    );
    assert_eq!(
        std::env::var("JEV_GENERATION_API_KEY").ok().as_deref(),
        Some("legacy-secret")
    );
    let root = tempfile::tempdir()?;
    let result = tools::run_bash(
        "test -z \"${TYPESAFE_API_KEY:-}\" && test -z \"${JEV_GENERATION_API_KEY:-}\"",
        root.path(),
        1000,
        &Signal::never(),
        100,
        None,
    )
    .await?;
    assert!(result.ok, "{}", result.output);
    Ok(())
}

#[tokio::test]
async fn atomic_writes_preserve_group_permissions_and_honor_umask() -> Result<()> {
    const CHILD: &str = "JEV_TOOLS_UMASK_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = tokio::process::Command::new("bash")
            .args(["-c", "umask 077; exec \"$1\" --exact atomic_writes_preserve_group_permissions_and_honor_umask --nocapture", "_"])
            .arg(std::env::current_exe()?).env(CHILD, "1").output().await?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let existing = root.path().join("existing.txt");
    fs::write(&existing, "old")?;
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o664))?;
    tools::atomic_write(&existing, "new", &Signal::never()).await?;
    tools::atomic_write(&root.path().join("new.txt"), "new", &Signal::never()).await?;
    assert_eq!(fs::metadata(&existing)?.permissions().mode() & 0o777, 0o664);
    assert_eq!(
        fs::metadata(root.path().join("new.txt"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn tool_approval_and_public_future_send_contracts() {
    let tools = tools::built_in_tools();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        [
            "list_files",
            "read_file",
            "write_file",
            "write_files",
            "edit_file",
            "bash",
            "set_plan"
        ]
    );
    for tool in &tools {
        assert_eq!(
            tools::auto_approved(tool, None),
            tool.effect != jev_core::types::ToolEffect::Shell
        );
        assert_eq!(
            tools::auto_approved(tool, Some(false)),
            tool.effect != jev_core::types::ToolEffect::Shell
        );
        assert_eq!(
            tools::auto_approved(tool, Some(true)),
            tool.effect == jev_core::types::ToolEffect::Read
        );
    }
    fn assert_send<T: Send>(_: T) {}
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<jev_core::types::Tool>();
    assert_send_sync::<ToolContext>();
    let signal = Signal::never();
    let context = context(std::path::Path::new("."));
    let args = ToolArgs::new();
    for tool in &tools {
        assert_send(tool.execute(&args, &context));
    }
    assert_send(tools::run_bash(
        "true",
        &context.workspace,
        1000,
        &signal,
        100,
        None,
    ));
    assert_send(tools::atomic_write(
        std::path::Path::new("test"),
        "",
        &signal,
    ));
    assert_send(tools::atomic_write_all(&[], &signal));
}

#[tokio::test]
async fn file_tools_reject_symlink_escapes_and_invalid_targets_without_writes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape"))?;
    std::os::unix::fs::symlink(outside.path().join("missing"), root.path().join("dangling"))?;
    let context = context(root.path());
    for path in ["../outside.txt", "escape/new/file.txt", "dangling"] {
        assert!(
            execute("write_file", json!({"path":path,"content":"no"}), &context)
                .await
                .is_err()
        );
    }
    let manifest = json!({"escape/new.py":"print(","main.py":"print("});
    let error = execute(
        "write_files",
        json!({"files":manifest.to_string()}),
        &context,
    )
    .await;
    assert!(error.is_err_and(|error| error.message().contains("escapes workspace")));
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    fs::write(root.path().join("real.txt"), "original")?;
    std::os::unix::fs::symlink("real.txt", root.path().join("alias.txt"))?;
    assert!(
        tools::atomic_write(&root.path().join("alias.txt"), "new", &Signal::never())
            .await
            .is_err()
    );
    assert!(fs::symlink_metadata(root.path().join("alias.txt"))?.is_symlink());
    assert_eq!(
        fs::read_to_string(root.path().join("real.txt"))?,
        "original"
    );
    fs::write(root.path().join("large.txt"), "x".repeat(2_000_001))?;
    let error = execute(
        "edit_file",
        json!({"path":"large.txt","old_text":"x","new_text":""}),
        &context,
    )
    .await;
    assert!(error.is_err_and(|error| error.message().contains("at most 2MB")));
    let error = execute(
        "edit_file",
        json!({"path":".","old_text":"x","new_text":""}),
        &context,
    )
    .await;
    assert!(error.is_err_and(|error| error.message().contains("regular file")));
    Ok(())
}

#[tokio::test]
async fn write_files_updates_permissions_and_validates_without_running_top_level_code() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let context = context(root.path());
    let main = "from pkg.mod import f\nopen('side-effect.txt', 'w').write(f())\n";
    let manifest =
        json!({"main.py":main,"pkg/__init__.py":"","pkg/mod.py":"def f():\n    return 'first'\n"});
    execute(
        "write_files",
        json!({"files":manifest.to_string()}),
        &context,
    )
    .await?;
    assert!(!root.path().join("side-effect.txt").exists());
    fs::set_permissions(
        root.path().join("main.py"),
        fs::Permissions::from_mode(0o755),
    )?;
    let manifest =
        json!({"main.py":main,"pkg/__init__.py":"","pkg/mod.py":"def f():\n    return 'second'\n"});
    let written = execute(
        "write_files",
        json!({"files":manifest.to_string()}),
        &context,
    )
    .await?;
    assert_eq!(
        written.output,
        "Wrote 3 files:\nmain.py\npkg/__init__.py\npkg/mod.py"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("pkg/mod.py"))?,
        "def f():\n    return 'second'\n"
    );
    assert_eq!(
        fs::metadata(root.path().join("main.py"))?
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert!(!root.path().join("side-effect.txt").exists());
    assert_eq!(fs::read_dir(root.path().join("pkg"))?.count(), 2);
    context.run_context.dispose();
    Ok(())
}

#[tokio::test]
async fn bash_exit_signal_uses_posix_names() -> Result<()> {
    let root = tempfile::tempdir()?;
    for signal in ["ALRM", "VTALRM", "TERM"] {
        let result = tools::run_bash(
            &format!("kill -{signal} $$"),
            root.path(),
            1000,
            &Signal::never(),
            100,
            None,
        )
        .await?;
        assert!(!result.ok);
        let data = result
            .data
            .ok_or_else(|| jev_sdk::Error::failed("Missing Bash metadata"))?;
        assert_eq!(data["exitCode"], serde_json::Value::Null);
        assert_eq!(data["signal"], format!("SIG{signal}"));
        assert_eq!(data["timedOut"], false);
    }
    Ok(())
}

#[tokio::test]
async fn nonregular_file_targets_fail_before_opening_or_committing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let fifo = root.path().join("fifo");
    let status = tokio::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .await?;
    assert!(status.success());
    let context = context(root.path());
    let read = execute("read_file", json!({"path":"fifo"}), &context).await;
    assert!(read.is_err_and(|error| error.message().contains("regular file")));
    fs::write(root.path().join("main.py"), "original\n")?;
    fs::create_dir_all(root.path().join("pkg/mod.py"))?;
    let manifest = json!({"main.py":"from pkg.mod import f\nprint(f())\n","pkg/__init__.py":"","pkg/mod.py":"def f():\n    return 1\n"});
    let error = execute(
        "write_files",
        json!({"files":manifest.to_string()}),
        &context,
    )
    .await;
    assert!(error.is_err_and(|error| error.message().contains("not a regular file")));
    assert_eq!(
        fs::read_to_string(root.path().join("main.py"))?,
        "original\n"
    );
    assert!(!root.path().join("pkg/__init__.py").exists());
    assert_eq!(fs::read_dir(root.path())?.count(), 3);
    assert_eq!(fs::read_dir(root.path().join("pkg"))?.count(), 1);
    context.run_context.dispose();
    Ok(())
}
