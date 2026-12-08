use std::io::Write;
use std::sync::{Arc, Mutex};

use jev_core::harness::{HarnessOptions, JournalDirectory};
use jev_core::print::{PrintOptions, Printer, print_run};
use jev_core::types::{EventBody, Fields, HarnessEvent, RunStatus, Tool, ToolEffect, ToolResult};
use jev_sdk::testing::{ScriptedProvider, choice_answer, response};
use jev_sdk::{Result, Signal};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn text(&self) -> Result<String> {
        let bytes = self
            .0
            .lock()
            .map_err(|error| jev_sdk::Error::failed(error.to_string()))?
            .clone();
        String::from_utf8(bytes).map_err(|error| jev_sdk::Error::failed(error.to_string()))
    }
}

fn event(value: Value) -> Result<HarnessEvent> {
    Ok(serde_json::from_value(value)?)
}

#[test]
fn streams_partial_lines_once_and_sanitizes_terminal_output() -> Result<()> {
    let stderr = Buffer::default();
    let mut printer = Printer::new(Box::new(stderr.clone()), None, false);
    for (kind, data) in [
        (
            "tool_start",
            json!({"tool":"bash", "args":{"command":"echo hello"}}),
        ),
        ("tool_output", json!({"stream":"stdout", "text":"hell"})),
        (
            "tool_output",
            json!({"stream":"stdout", "text":"o\u{1b}[31m\nlast"}),
        ),
        (
            "tool_end",
            json!({"turn":1,"tool":"bash","args":{"command":"echo hello"},"result":{"ok":true,"output":"hello\nlast"},"durationMs":1}),
        ),
    ] {
        printer.on_event(&event(
            json!({"type":kind,"data":data,"runId":"r1","timestamp":"t","elapsedMs":0,"turn":1}),
        )?)?;
    }
    let text = stderr.text()?;
    assert_eq!(text.matches("hello").count(), 2);
    assert_eq!(text.matches("  │ hello\n").count(), 1);
    assert_eq!(text.matches("  │ last\n").count(), 1);
    assert!(!text.contains('\u{1b}'));
    Ok(())
}

#[tokio::test]
async fn non_tty_print_denies_writes_and_json_only_contains_harness_events() -> Result<()> {
    let root = tempfile::tempdir()?;
    let provider = ScriptedProvider::responder(Box::new(|_, questions| {
        let answers = questions
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, question)| {
                let answer = choice_answer(
                    "write_file",
                    &question["criteria"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(|key| (key.as_str(), f64::from(key == "write_file")))
                        .collect::<Vec<_>>(),
                );
                (key.clone(), answer)
            })
            .collect();
        Ok(response(Value::Object(answers)))
    }));
    let mut harness = HarnessOptions::new(root.path(), provider);
    harness.journal_directory = JournalDirectory::Disabled;
    harness.max_turns = 1;
    harness.tools = Some(vec![Tool {
        name: "write_file".to_owned(),
        description: "Write a file.".to_owned(),
        fields: Fields::new(),
        effect: ToolEffect::Write,
        handler: Arc::new(|_, context| {
            Box::pin(async move {
                std::fs::write(context.workspace.join("blocked.txt"), "blocked")?;
                Ok(ToolResult::ok("Wrote blocked.txt."))
            })
        }),
    }]);
    let stdout = Buffer::default();
    let stderr = Buffer::default();
    let options = PrintOptions {
        harness,
        prompt: "Write blocked.txt".to_owned(),
        stdout: Box::new(stdout.clone()),
        stderr: Box::new(stderr.clone()),
        stderr_is_tty: false,
        yes: false,
        confirm_writes: true,
        json: true,
        signal: Signal::never(),
        confirm: None,
    };
    fn send<T: Send>(_: &T) {}
    send(&options);
    let run = print_run(options);
    send(&run);
    let result = run.await?;
    assert_eq!(result.status, RunStatus::Limited, "{}", result.summary);
    assert!(!root.path().join("blocked.txt").exists());
    assert!(
        stderr
            .text()?
            .contains("needs confirmation; run with --yes")
    );
    let events: Vec<HarnessEvent> = stdout
        .text()?
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(matches!(events.first().unwrap().body, EventBody::Start(_)));
    assert!(matches!(events.last().unwrap().body, EventBody::End(_)));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.body, EventBody::ToolEnd(_)))
            .count(),
        1
    );
    Ok(())
}
