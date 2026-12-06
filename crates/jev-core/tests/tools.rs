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
async fn edits_require_one_nonoverlapping_and_nonempty_match() -> Result<()> {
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
