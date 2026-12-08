use std::io::Write;
use std::sync::{Arc, Mutex};

use jev_sdk::{Error, Result, Signal};

use crate::harness::{AuthorizeHook, Harness, HarnessOptions};
use crate::render_plain::{self, RenderOpts};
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
                width: None,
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

    pub fn resolve(&mut self, tool: &str, allowed: bool) {
        self.state.apply_session(&SessionEvent::PermissionResult {
            tool: tool.to_owned(),
            allowed,
        });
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
            let name = tool.name.clone();
            let allowed = match confirm {
                Some(confirm) => confirm(tool, args, signal).await?,
                None => false,
            };
            printer
                .lock()
                .map_err(|error| Error::failed(error.to_string()))?
                .resolve(&name, allowed);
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
