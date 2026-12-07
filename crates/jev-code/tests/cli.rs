use std::process::Command;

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
