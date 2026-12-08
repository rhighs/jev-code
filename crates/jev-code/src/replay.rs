use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use clap::Parser;
use jev_core::replay;
use jev_core::transcript::Tone;
use jev_core::types::HarnessEvent;
use jev_sdk::AbortController;
use jev_sdk::Error;
use jev_sdk::Result;
use jev_tui::app;
use jev_tui::app::Command;
use jev_tui::app::Update;
use jev_tui::theme::Theme;

#[derive(Debug, Parser)]
#[command(disable_help_flag = true, disable_version_flag = true)]
struct Args {
    #[arg(long)]
    plain: bool,
    #[arg(long)]
    speed: Option<String>,
    #[arg(long, short = 'h')]
    help: bool,
    id: Option<String>,
}

const HELP: &str = "jev-code replay <run-id|file.jsonl> [--speed <x>] [--plain]\n";

pub async fn run(argv: &[String], cwd: &Path, tty: bool, theme: Theme) -> Result<u8> {
    let args =
        Args::try_parse_from(std::iter::once("replay").chain(argv.iter().map(String::as_str)))
            .map_err(|error| Error::failed(error.to_string()))?;
    if args.help {
        write!(std::io::stdout(), "{HELP}")?;
        return Ok(0);
    }
    let id = args
        .id
        .ok_or_else(|| Error::failed("Use replay <run-id> [--speed <x>] [--plain]."))?;
    let speed = args.speed.as_deref().unwrap_or("0").trim();
    let speed = if speed.is_empty() {
        Some(0.0)
    } else {
        speed.parse::<f64>().ok()
    }
    .filter(|value| value.is_finite() && *value >= 0.0)
    .ok_or_else(|| Error::failed("--speed must be a number >= 0."))?;
    let path = replay::find_journal(cwd, &id)
        .await?
        .ok_or_else(|| Error::failed(format!("No journal found for run {id}.")))?;
    let events = replay::read_journal(&path).await?;
    let warning = replay::check_schema(&events)?;
    let controller = AbortController::new();
    let signal = controller.signal();
    if tty && !args.plain {
        interactive(events, warning, speed, controller, theme).await
    } else {
        if let Some(warning) = warning {
            writeln!(std::io::stderr(), "replay: {warning}")?;
        }
        let mut stdout = std::io::stdout();
        let playback = replay::replay_plain(
            &events,
            &mut stdout,
            Box::new(std::io::stderr()),
            std::io::stderr().is_terminal(),
            speed,
            &signal,
        );
        tokio::pin!(playback);
        tokio::select! {
            result = &mut playback => {
                result?;
                Ok(0)
            }
            stopped = tokio::signal::ctrl_c() => {
                stopped?;
                controller.abort("Cancelled by user.");
                playback.await?;
                Ok(130)
            }
        }
    }
}

async fn interactive(
    events: Vec<HarnessEvent>,
    warning: Option<String>,
    speed: f64,
    controller: AbortController,
    theme: Theme,
) -> Result<u8> {
    let (updates, receiver) = mpsc::channel();
    let (commands, input) = mpsc::channel();
    let _ = updates.send(Update::Note(
        "Replay - read-only. /exit to close.".to_owned(),
        Tone::Plain,
    ));
    if let Some(warning) = warning {
        let _ = updates.send(Update::Note(warning, Tone::Warning));
    }
    let mut ui = tokio::task::spawn_blocking(move || app::run(theme, &receiver, &commands));
    let signal = controller.signal();
    let output = updates.clone();
    let playback = replay::drive(
        &events,
        speed,
        move |event| {
            let _ = output.send(Update::Harness(Box::new(event.clone())));
            Ok(())
        },
        &signal,
    );
    tokio::pin!(playback);
    let mut finished = false;
    let mut closing = None;
    let mut poll = tokio::time::interval(Duration::from_millis(20));
    loop {
        if closing.is_some() && finished {
            let _ = updates.send(Update::Close);
            ui.await
                .map_err(|error| Error::failed(error.to_string()))??;
            return Ok(closing.unwrap_or(0));
        }
        tokio::select! {
            result = &mut ui => {
                controller.abort("Session closed.");
                if !finished {
                    playback.await?;
                }
                result.map_err(|error| Error::failed(error.to_string()))??;
                return Ok(0);
            }
            result = &mut playback, if !finished => {
                result?;
                finished = true;
                let _ = updates.send(Update::Note("Replay finished. /trace [n] - /exit".to_owned(), Tone::Plain));
            }
            _ = poll.tick() => {
                while let Ok(command) = input.try_recv() {
                    match command {
                        Command::Exit => {
                            closing = Some(0);
                            controller.abort("Session closed.");
                        }
                        Command::Submit(text) if text == "/exit" => {
                            closing = Some(0);
                            controller.abort("Session closed.");
                        }
                        Command::Interrupt { .. } => {
                            closing = Some(130);
                            controller.abort("Session closed.");
                        }
                        Command::Submit(text) if text == "/trace" || text.starts_with("/trace ") => {
                            let count = text.split_whitespace().nth(1).unwrap_or("10").parse::<usize>();
                            match count {
                                Ok(count) if count > 0 => { let _ = updates.send(Update::Trace(count.min(20))); }
                                _ => { let _ = updates.send(Update::Note("Use /trace [n].".to_owned(), Tone::Warning)); }
                            }
                        }
                        _ => { let _ = updates.send(Update::Note("Replay is read-only. Use /trace [n] or /exit.".to_owned(), Tone::Plain)); }
                    }
                }
            }
        }
    }
}
