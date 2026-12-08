use jev_core::transcript::{SessionEvent, Tone, Transcript};
use jev_core::types::HarnessEvent;
use jev_tui::render::{Ctx, item, live};
use jev_tui::theme::{ColorTier, GlyphTier, Theme};
use ratatui::backend::TestBackend;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::{Terminal, buffer::Buffer};
use serde_json::json;

fn mono() -> Theme {
    Theme::new(ColorTier::Mono, GlyphTier::Blocks)
}

fn events() -> Result<Vec<HarnessEvent>, String> {
    include_str!("../../jev-core/tests/fixtures/events-baseline.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|error| format!("{error}: {line}")))
        .collect()
}

fn draw(lines: Vec<Line<'static>>, width: u16) -> Vec<String> {
    let height = u16::try_from(lines.len().max(1)).unwrap_or(u16::MAX);
    let mut terminal =
        Terminal::new(TestBackend::new(width, height)).unwrap_or_else(|never| match never {});
    let drawn = terminal.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()));
    assert!(drawn.is_ok());
    rows(terminal.backend().buffer())
}

fn rows(buffer: &Buffer) -> Vec<String> {
    let width = usize::from(buffer.area.width);
    buffer
        .content
        .chunks(width)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

#[test]
fn app_trace_shows_only_the_requested_decisions() -> Result<(), String> {
    use jev_tui::app::{App, Update};

    let mut app = App::new(mono());
    for event in events()? {
        app.update(Update::Harness(Box::new(event)));
    }
    let _ = app.printable(100);
    app.update(Update::Trace(2));
    let text = draw(app.printable(100), 100).join("\n");
    assert!(text.contains("trace · 2 decisions"), "{text}");
    assert_eq!(text.matches("action →").count(), 2, "{text}");
    Ok(())
}

#[test]
fn app_new_run_resets_counts_and_keeps_earlier_scrollback() -> Result<(), String> {
    use jev_tui::app::{App, Update};

    let mut app = App::new(mono());
    app.update(Update::Note("Earlier note".to_owned(), Tone::Plain));
    let events = events()?;
    for event in &events {
        app.update(Update::Harness(Box::new(event.clone())));
    }
    assert!(app.transcript.requests > 0);
    let mut scrollback = app.printable(100);
    app.update(Update::StartRun);
    assert_eq!(app.transcript.requests, 0);
    assert_eq!(app.transcript.turn, 0);
    assert!(app.transcript.decisions.is_empty());
    assert_eq!(app.transcript.files, ["hello.txt"]);
    let mut start = events[0].clone();
    if let jev_core::types::EventBody::Start(data) = &mut start.body {
        data.prompt = "Follow-up task".to_owned();
    }
    app.update(Update::Harness(Box::new(start)));
    scrollback.extend(app.printable(100));
    let text = draw(scrollback, 100).join("\n");
    assert_eq!(text.matches("Earlier note").count(), 1, "{text}");
    assert_eq!(
        text.matches("Write hello into hello.txt and print it.")
            .count(),
        1,
        "{text}"
    );
    assert_eq!(text.matches("Follow-up task").count(), 1, "{text}");
    assert!(text.contains("[completed]"), "{text}");
    Ok(())
}

#[test]
fn replays_a_recorded_run_into_the_transcript() -> Result<(), String> {
    let events = events()?;
    let mut transcript = Transcript::new();
    for event in &events {
        transcript.apply(event);
    }
    assert!(transcript.live.is_none());
    assert_eq!(transcript.files, ["hello.txt"]);
    let ctx = Ctx::new(mono(), 60);
    let lines = transcript
        .items
        .iter()
        .flat_map(|entry| item(entry, ctx))
        .collect();
    let screen = draw(lines, 60);
    let text = screen.join("\n");
    assert_eq!(screen[0], "› Write hello into hello.txt and print it.");
    assert!(screen[1].starts_with("── turn 1 · 0 files"), "{text}");
    assert!(text.contains("✓ write_file hello.txt · "), "{text}");
    assert!(text.contains("  │   1  hello"), "{text}");
    assert!(text.contains("✓ bash "), "{text}");
    assert!(text.contains("[completed]"), "{text}");
    assert!(text.contains("  Wrote hello.txt."), "{text}");
    assert!(
        text.lines()
            .last()
            .is_some_and(|line| line.contains("run <run>")),
        "{text}"
    );
    Ok(())
}

#[test]
fn live_card_streams_source_and_decision_strip() -> Result<(), String> {
    let events = events()?;
    let mut transcript = Transcript::new();
    let mut snapshot = None;
    for event in &events {
        transcript.apply(event);
        if transcript
            .live
            .as_ref()
            .is_some_and(|live| live.card.tool == "write_file" && live.source.is_some())
        {
            snapshot = Some(transcript.clone());
        }
    }
    let state = snapshot.expect("expected live write_file snapshot");
    let current = state.live.as_ref().expect("expected live state");
    let screen = draw(live(current, &state, Ctx::new(mono(), 60), 8, 0), 60);
    assert_eq!(screen[0], "◐ write_file hello.txt · running · 10 req");
    assert_eq!(screen[1], "  │   1  hello", "{screen:?}");
    assert!(
        screen.last().is_some_and(|line| line.contains(" req")),
        "{screen:?}"
    );
    Ok(())
}

#[test]
fn approval_preview_shows_pending_write() {
    let mut transcript = Transcript::new();
    let args = json!({"path": "src/a.rs", "content": "fn a() {}\n"})
        .as_object()
        .cloned()
        .expect("expected JSON object");
    transcript.apply_session(&SessionEvent::Permission {
        tool: "write_file".into(),
        args,
    });
    let current = transcript.live.as_ref().expect("expected live state");
    let screen = draw(live(current, &transcript, Ctx::new(mono(), 50), 8, 0), 50);
    assert_eq!(screen[0], "? write_file src/a.rs · needs approval · 0 req");
    assert_eq!(screen[1], "  │   1  fn a() {}");
    assert_eq!(screen[2], "⠋ choosing…");
}

#[test]
fn ascii_tier_and_narrow_width_stay_inside_the_frame() -> Result<(), String> {
    let theme = Theme::new(ColorTier::Ansi16, GlyphTier::Ascii);
    let mut transcript = Transcript::new();
    for event in &events()? {
        transcript.apply(event);
    }
    transcript.trace(2);
    let lines: Vec<Line<'static>> = transcript
        .items
        .iter()
        .flat_map(|entry| item(entry, Ctx::new(theme, 24)))
        .collect();
    assert!(lines.iter().all(|line| line.width() <= 24));
    let screen = draw(lines, 24).join("\n");
    assert!(screen.contains("+ write_file"), "{screen}");
    assert!(!screen.contains('│'), "{screen}");
    assert!(!screen.contains('·'), "{screen}");
    assert!(!screen.contains('…'), "{screen}");
    assert!(!screen.contains('→'), "{screen}");
    let args = json!({"command": "cargo test"})
        .as_object()
        .cloned()
        .expect("expected JSON object");
    let mut pending = Transcript::new();
    pending.apply_session(&SessionEvent::Permission {
        tool: "bash".into(),
        args,
    });
    let current = pending.live.as_ref().expect("expected live state");
    let live_screen = draw(live(current, &pending, Ctx::new(theme, 60), 8, 0), 60).join("\n");
    assert!(live_screen.contains("choosing..."), "{live_screen}");
    assert!(!live_screen.contains('·'), "{live_screen}");
    assert!(!live_screen.contains('…'), "{live_screen}");
    let overlay = draw(jev_tui::approval::overlay(current, theme, 60, false), 60).join("\n");
    assert!(overlay.contains("y allow - n deny - a always"), "{overlay}");
    assert!(!overlay.contains('·'), "{overlay}");
    Ok(())
}

#[test]
fn app_screen_shows_approval_overlay_above_the_composer() {
    use jev_tui::app::{App, Command, Update};
    use jev_tui::approval::Answer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = App::new(mono());
    let args = json!({"command": "cargo test"})
        .as_object()
        .cloned()
        .expect("expected JSON object");
    app.update(Update::Session(SessionEvent::Permission {
        tool: "bash".into(),
        args,
    }));
    let screen = app.screen(50);
    assert_eq!(screen.cursor, (2, 5));
    let rows = draw(screen.lines, 50);
    assert_eq!(
        rows,
        [
            "? bash cargo test · needs approval · 0 req",
            "⠋ choosing…",
            "─".repeat(50).as_str(),
            "? Allow bash cargo test?",
            "  y allow · n deny · a always",
            "› describe a task, or /help",
        ]
    );
    let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
    assert_eq!(app.key(key('y')), Some(Command::Answer(Answer::Allow)));
    assert_eq!(app.key(key('h')), None);
    assert_eq!(app.key(key('y')), None);
    let drafting = draw(app.screen(70).lines, 70);
    assert_eq!(
        drafting[4],
        "  send or erase your line, then y allow · n deny · a always"
    );
}

#[test]
fn app_prints_finished_items_once() -> Result<(), String> {
    use jev_tui::app::{App, Update};

    let mut app = App::new(mono());
    for event in events()? {
        app.update(Update::Harness(Box::new(event)));
    }
    let first = app.printable(60);
    assert!(first.len() > 10);
    assert!(app.printable(60).is_empty());
    let idle = draw(app.screen(60).lines, 60);
    assert_eq!(idle, ["› describe a task, or /help"]);
    Ok(())
}
