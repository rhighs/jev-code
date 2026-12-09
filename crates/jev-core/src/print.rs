use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::harness::{AuthorizeHook, Harness, HarnessOptions};
use crate::render_plain::{self, RenderOpts};
use crate::signal::Signal;
use crate::terminal_style;
use crate::tools;
use crate::transcript::{Item, SessionEvent, Transcript};
use crate::types::{Decoder, EventBody, HarnessEvent, RunResult, ToolArgs};

pub struct Printer {
    stderr: Box<dyn Write + Send>,
    json: Option<Box<dyn Write + Send>>,
    opts: RenderOpts,
    state: Transcript,
    printed: usize,
    partial: String,
    streamed: bool,
}

impl Printer {
    #[must_use]
    pub fn new(
        stderr: Box<dyn Write + Send>,
        json: Option<Box<dyn Write + Send>>,
        tty: bool,
    ) -> Self {
        Self {
            stderr,
            json,
            opts: RenderOpts {
                color: terminal_style::terminal_color(
                    tty,
                    std::env::var("NO_COLOR").ok().as_deref(),
                    std::env::var("TERM").ok().as_deref(),
                ),
            },
            state: Transcript::new(),
            printed: 0,
            partial: String::new(),
            streamed: false,
        }
    }

    fn write(&mut self, lines: &[String]) -> Result<()> {
        for line in lines {
            writeln!(self.stderr, "{line}")?;
        }
        self.stderr.flush()?;
        Ok(())
    }

    fn stream(&mut self, text: &str) -> Result<()> {
        self.partial.push_str(text);
        let mut lines: Vec<_> = self.partial.split('\n').map(str::to_owned).collect();
        self.partial = lines.pop().unwrap_or_default();
        if !lines.is_empty() {
            self.streamed = true;
            self.write(
                &lines
                    .iter()
                    .map(|line| format!("  │ {}", terminal_style::display_text(line)))
                    .collect::<Vec<_>>(),
            )?;
        }
        Ok(())
    }

    pub fn on_event(&mut self, event: &HarnessEvent) -> Result<()> {
        if let Some(json) = &mut self.json {
            serde_json::to_writer(&mut *json, event)?;
            writeln!(json)?;
            json.flush()?;
            return Ok(());
        }

        self.state.apply(event);
        match &event.body {
            EventBody::Text(data) if data.progress.ast.is_some() => {
                if let Some(live) = &self.state.live {
                    self.write(&[render_plain::render_step(
                        live,
                        data.progress.decoder == Decoder::Search,
                    )])?;
                }
            }
            EventBody::ToolOutput(data) => self.stream(&data.text)?,
            EventBody::ToolEnd(_) if !self.partial.is_empty() => self.stream("\n")?,
            _ => {}
        }

        let mut lines = Vec::new();
        for item in &self.state.items[self.printed..] {
            if matches!(item, Item::Summary(_)) {
                continue;
            }
            let mut item = item.clone();
            if self.streamed
                && let Item::Tool(tool) = &mut item
            {
                tool.body = None;
            }
            lines.extend(render_plain::render_item(&item, self.opts));
        }
        self.write(&lines)?;
        if matches!(event.body, EventBody::ToolEnd(_)) {
            self.streamed = false;
        }
        self.printed = self.state.items.len();
        Ok(())
    }

    pub fn permission(&mut self, tool: &str, args: ToolArgs) -> Result<()> {
        self.state.apply_session(&SessionEvent::Permission {
            tool: tool.to_owned(),
            args,
        });
        if self.json.is_none()
            && let Some(live) = &self.state.live
        {
            self.write(&render_plain::render_item(
                &Item::Tool(live.card.clone()),
                self.opts,
            ))?;
        }
        Ok(())
    }

    pub fn resolve(&mut self, allowed: bool) {
        self.state
            .apply_session(&SessionEvent::PermissionResult { allowed });
    }

    #[must_use]
    pub fn summary(&self) -> Vec<String> {
        match self.state.items.last() {
            Some(Item::Summary(summary)) => render_plain::render_summary(summary, self.opts),
            _ => Vec::new(),
        }
    }
}

pub struct PrintOptions {
    pub harness: HarnessOptions,
    pub prompt: String,
    pub stdout: Box<dyn Write + Send>,
    pub stderr: Box<dyn Write + Send>,
    pub stderr_is_tty: bool,
    pub yes: bool,
    pub confirm_writes: bool,
    pub json: bool,
    pub signal: Signal,
    pub confirm: Option<AuthorizeHook>,
}

pub async fn print_run(mut opts: PrintOptions) -> Result<RunResult> {
    let json = opts
        .json
        .then(|| std::mem::replace(&mut opts.stdout, Box::new(std::io::sink())));
    let printer = Arc::new(Mutex::new(Printer::new(
        opts.stderr,
        json,
        opts.stderr_is_tty,
    )));
    let events = Arc::clone(&printer);
    opts.harness.on_event = Some(Arc::new(move |event| {
        let result = events
            .lock()
            .map_err(|error| Error::failed(error.to_string()))
            .and_then(|mut printer| printer.on_event(&event));
        Box::pin(async move { result })
    }));
    let permissions = Arc::clone(&printer);
    opts.harness.authorize = Some(Arc::new(move |tool, args, signal| {
        let printer = Arc::clone(&permissions);
        let confirm = opts.confirm.clone();
        Box::pin(async move {
            if opts.yes || tools::auto_approved(&tool, Some(opts.confirm_writes)) {
                return Ok(true);
            }
            {
                let mut printer = printer
                    .lock()
                    .map_err(|error| Error::failed(error.to_string()))?;
                printer.permission(&tool.name, args.clone())?;
                if confirm.is_some() {
                    write!(printer.stderr, "Execute? [y/N] ")?;
                    printer.stderr.flush()?;
                } else {
                    writeln!(
                        printer.stderr,
                        "Tool {} needs confirmation; run with --yes for unattended execution.",
                        tool.name
                    )?;
                }
            }
            let allowed = match confirm {
                Some(confirm) => confirm(tool, args, signal).await?,
                None => false,
            };
            printer
                .lock()
                .map_err(|error| Error::failed(error.to_string()))?
                .resolve(allowed);
            Ok(allowed)
        })
    }));

    let result = Harness::new(opts.harness)?
        .run(&opts.prompt, Some(&opts.signal))
        .await?;
    if !opts.json {
        let summary = printer
            .lock()
            .map_err(|error| Error::failed(error.to_string()))?
            .summary();
        writeln!(opts.stdout, "{}", summary.join("\n"))?;
        opts.stdout.flush()?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::{PrintOptions, Printer, print_run};
    use crate::error::{Error, Result};
    use crate::harness::{HarnessOptions, JournalDirectory};
    use crate::signal::Signal;
    use crate::testing::{ScriptedProvider, choice_answer, response};
    use crate::types::{EventBody, HarnessEvent, RunStatus};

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
                .map_err(|error| Error::failed(error.to_string()))?
                .clone();
            String::from_utf8(bytes).map_err(|error| Error::failed(error.to_string()))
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
                    let criteria = question["criteria"].as_object().unwrap();
                    let chosen = if criteria.contains_key("write_file") {
                        "write_file"
                    } else if criteria.contains_key("plan_0") {
                        "plan_0"
                    } else {
                        criteria.keys().next().map_or("", String::as_str)
                    };
                    let answer = choice_answer(
                        chosen,
                        &criteria
                            .keys()
                            .map(|label| (label.as_str(), f64::from(label == chosen)))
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
        let stdout = Buffer::default();
        let stderr = Buffer::default();
        let result = print_run(PrintOptions {
            harness,
            prompt: "Write blocked.txt with \"blocked\".".to_owned(),
            stdout: Box::new(stdout.clone()),
            stderr: Box::new(stderr.clone()),
            stderr_is_tty: false,
            yes: false,
            confirm_writes: true,
            json: true,
            signal: Signal::never(),
            confirm: None,
        })
        .await?;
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
}
