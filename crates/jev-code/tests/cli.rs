use std::process::Command;

#[cfg(unix)]
fn pty(mode: &str) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pty.py"))
        .arg(env!("CARGO_BIN_EXE_jev-code"))
        .arg(mode)
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_json_keeps_stdout_clean_and_restores_the_terminal()
-> Result<(), Box<dyn std::error::Error>> {
    pty("redirected")
}

#[cfg(unix)]
#[test]
fn interactive_terminal_draws_and_restores() -> Result<(), Box<dyn std::error::Error>> {
    pty("terminal")
}

#[cfg(unix)]
#[test]
fn cursor_query_timeout_restores_the_terminal() -> Result<(), Box<dyn std::error::Error>> {
    pty("timeout")
}

#[test]
fn binary_help_and_version_work_without_a_key() -> Result<(), Box<dyn std::error::Error>> {
    let help = Command::new(env!("CARGO_BIN_EXE_jev-code"))
        .arg("--help")
        .env_remove("TYPESAFE_API_KEY")
        .output()?;
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout)?;
    assert!(text.starts_with("jev-code [options]"));
    assert!(text.contains("login                   Enter your typesafe.ai API key"));
    assert!(!text.contains("max-proposals"));
    assert!(!text.contains("provider login"));
    let version = Command::new(env!("CARGO_BIN_EXE_jev-code"))
        .arg("--version")
        .output()?;
    assert!(version.status.success());
    assert_eq!(String::from_utf8(version.stdout)?, "jev-code 0.4.0\n");
    Ok(())
}

fn isolated(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jev-code"));
    command
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("TYPESAFE_API_KEY")
        .env_remove("TYPESAFE_BASE_URL")
        .env_remove("TYPESAFE_DEFAULT_MODEL");
    command
}

#[test]
fn missing_key_empty_task_and_decide_have_the_expected_exit_codes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    for (argv, code, message) in [
        (vec!["-p", "task"], 1, "No API key"),
        (vec![], 1, "Supply a coding task"),
        (vec!["decide", "--true", "yes"], 125, "decide: No API key"),
        (
            vec!["--interactive", "task"],
            1,
            "--interactive requires a terminal",
        ),
        (
            vec!["--interactive", "--print"],
            1,
            "Choose --interactive or --print",
        ),
    ] {
        let output = isolated(root.path()).args(argv).output()?;
        assert_eq!(output.status.code(), Some(code));
        assert!(String::from_utf8(output.stderr)?.contains(message));
    }
    Ok(())
}

#[test]
fn prompt_files_stdin_and_conflicts_are_checked_before_the_key()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::process::Stdio;

    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("task.txt"), "file task")?;
    let output = isolated(root.path())
        .args(["--prompt-file", "task.txt"])
        .output()?;
    assert!(String::from_utf8(output.stderr)?.contains("No API key"));
    let output = isolated(root.path())
        .args(["--prompt-file", "task.txt", "other task"])
        .output()?;
    assert!(String::from_utf8(output.stderr)?.contains("not both"));
    for (input, message) in [
        ("stdin task".to_owned(), "No API key"),
        ("x".repeat(32_001), "Stdin prompt exceeds 32000"),
    ] {
        let mut child = isolated(root.path())
            .args(["--prompt-file", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("Missing child stdin")?
            .write_all(input.as_bytes())?;
        let output = child.wait_with_output()?;
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8(output.stderr)?.contains(message));
    }
    Ok(())
}

#[test]
fn replay_plain_does_not_need_a_key() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../jev-core/tests/fixtures/events-baseline.jsonl");
    let output = isolated(root.path())
        .arg("replay")
        .arg(&fixture)
        .arg("--plain")
        .output()?;
    assert!(output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8(output.stdout)?,
        String::from_utf8(output.stderr)?
    );
    assert!(text.contains("Write hello into hello.txt and print it."));
    assert!(text.contains("[completed]"));
    let output = isolated(root.path())
        .args(["replay", "missing", "--speed", "bad"])
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)?.contains("--speed must be"));
    Ok(())
}

#[test]
fn ast_list_logout_and_resume_validation_work_without_network()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let output = isolated(root.path()).args(["ast", "list"]).output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("python"));
    let output = isolated(root.path()).arg("logout").output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("Removed the API key"));
    let output = isolated(root.path())
        .args(["--resume", "last", "task"])
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)?.contains("without a positional task"));
    Ok(())
}

#[test]
fn javascript_tool_modules_fail_clearly() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_jev-code"))
        .args(["--tools", "./tools.ts", "task"])
        .env_remove("TYPESAFE_API_KEY")
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)?
            .contains("JavaScript tool modules are not supported by the Rust build")
    );
    Ok(())
}

#[test]
fn removed_commands_and_options_fail_with_exit_one() -> Result<(), Box<dyn std::error::Error>> {
    for (args, expected) in [
        (vec!["provider", "list"], "Unknown command: provider."),
        (
            vec!["--max-proposals", "1", "--print", "task"],
            "--max-proposals",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_jev-code"))
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8(output.stderr)?.contains(expected));
    }
    Ok(())
}

#[test]
fn eval_flags_and_comparison_work_without_a_key() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    for (argv, message) in [
        (vec!["eval", "--help"], "eval [task]"),
        (vec!["eval", "list"], "guessing-game"),
    ] {
        let output = isolated(root.path()).args(argv).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8(output.stdout)?.contains(message));
    }
    for (argv, message) in [
        (vec!["eval", "a", "b"], "Use eval [task]"),
        (vec!["eval", "compare", "a"], "Use eval compare"),
        (
            vec!["eval", "--search-width", "9"],
            "--search-width must be 1-8",
        ),
        (vec!["eval", "--search-width", "0"], "positive integer"),
        (
            vec![
                "eval",
                "task",
                "--eval-out",
                "records",
                "--search-width",
                "2",
            ],
            "No API key",
        ),
    ] {
        let output = isolated(root.path()).args(argv).output()?;
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8(output.stderr)?.contains(message));
    }
    std::fs::write(root.path().join("a.json"), "[]")?;
    std::fs::write(root.path().join("b.json"), "[]")?;
    let output = isolated(root.path())
        .args(["eval", "compare", "a.json", "b.json"])
        .output()?;
    assert!(output.status.success());
    Ok(())
}
