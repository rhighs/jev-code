use jev_core::diff::diff_lines;
use jev_core::transcript::{Body, Item, SessionEvent, Tone, ToolItem, ToolStatus, Transcript};
use jev_core::types::HarnessEvent;
use jev_tui::app::{App, Command, SessionMeta, Update};
use jev_tui::approval::Answer;
use jev_tui::composer::POPUP_ROWS;
use jev_tui::render::{Ctx, live_item, transcript_lines, working};
use jev_tui::terminal::ScreenMode;
use jev_tui::theme::{ColorTier, GlyphTier, Role, Theme};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::{Terminal, buffer::Buffer};
use serde_json::json;
use std::time::{Duration, Instant};

fn dark() -> Theme {
    Theme::new(ColorTier::TrueColor, GlyphTier::Blocks)
}

fn mono() -> Theme {
    Theme::new(ColorTier::Mono, GlyphTier::Blocks)
}

const SAMPLE_EVENTS: &str = concat!(
    r#"{"type":"start","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":0,"data":{"schema":1,"prompt":"Write hello into hello.txt and print it.","workspace":"<ws>","decoder":"dynamic","limits":{"turns":50,"requests":512},"journal":null}}"#,
    "\n",
    r#"{"type":"turn","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"files":0,"plan":""}}"#,
    "\n",
    r#"{"type":"decision","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"choice":"write_file","confidence":1,"model":"scripted-test"}}"#,
    "\n",
    r#"{"type":"action","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"tool":"write_file"}}"#,
    "\n",
    r#"{"type":"text","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"field":"content","bytes":6,"done":true,"change":{"replace":"hello\n"},"decoder":"grid","step":1,"cursor":{"row":1,"column":0,"offset":6}}}"#,
    "\n",
    r#"{"type":"text","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"field":"path","bytes":9,"done":true,"change":{"replace":"hello.txt"},"decoder":"grid","step":1,"cursor":{"row":0,"column":9,"offset":9}}}"#,
    "\n",
    r#"{"type":"tool_start","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"tool":"write_file","args":{"path":"hello.txt","content":"hello\n"}}}"#,
    "\n",
    r#"{"type":"tool_end","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":1,"data":{"turn":1,"tool":"write_file","args":{"path":"hello.txt","content":"hello\n"},"result":{"ok":true,"output":"Wrote 6 bytes to hello.txt.","data":{"path":"<ws>/hello.txt","bytes":6}}}}"#,
    "\n",
    r#"{"type":"turn","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"files":1,"plan":""}}"#,
    "\n",
    r#"{"type":"decision","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"choice":"bash","confidence":1,"model":"scripted-test"}}"#,
    "\n",
    r#"{"type":"action","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"tool":"bash"}}"#,
    "\n",
    r#"{"type":"tool_start","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"tool":"bash","args":{"command":"cat hello.txt","cwd":"."}}}"#,
    "\n",
    r#"{"type":"tool_output","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"stream":"stdout","text":"hello\n"}}"#,
    "\n",
    r#"{"type":"tool_end","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":2,"data":{"turn":2,"tool":"bash","args":{"command":"cat hello.txt","cwd":"."},"result":{"ok":true,"output":"hello\n","data":{"exitCode":0}}}}"#,
    "\n",
    r#"{"type":"decision","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":3,"data":{"choice":"finish","confidence":1,"model":"scripted-test"}}"#,
    "\n",
    r#"{"type":"end","runId":"<run>","timestamp":"<ts>","elapsedMs":0,"turn":3,"data":{"status":"completed","summary":"Wrote hello.txt.\nBash exited with code 0.","modelSummary":null,"turns":3,"requests":3,"usage":{"inputTokens":30,"outputTokens":10},"startedAt":"<ts>","endedAt":"<ts>","durationMs":0}}"#,
    "\n",
);

fn events() -> Result<Vec<HarnessEvent>, String> {
    SAMPLE_EVENTS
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

fn draw_app(app: &mut App, width: u16, height: u16, now: Instant) -> Vec<String> {
    let mut terminal =
        Terminal::new(TestBackend::new(width, height)).unwrap_or_else(|never| match never {});
    let drawn = terminal.draw(|frame| app.render(frame, now));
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

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

#[test]
fn app_trace_shows_only_the_requested_decisions() -> Result<(), String> {
    let mut app = App::new(mono());
    for event in events()? {
        app.update(Update::Harness(Box::new(event)));
    }
    let _ = app.printable(100);
    app.update(Update::Trace(2));
    let text = draw(app.printable(100), 100).join("\n");
    assert!(text.contains("● trace  2 decisions"), "{text}");
    assert!(text.contains("⎿ "), "{text}");
    assert_eq!(text.matches("action →").count(), 2, "{text}");
    assert!(!text.contains(" · "), "{text}");
    Ok(())
}

#[test]
fn app_new_run_resets_counts_and_keeps_earlier_scrollback() -> Result<(), String> {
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
    assert!(text.contains("● completed"), "{text}");
    assert!(!text.contains(" · "), "{text}");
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
    let ctx = Ctx::new(dark(), 70, 0.0, false);
    let lines = transcript_lines(&transcript.items, ctx);
    let screen = draw(lines, 70);
    let text = screen.join("\n");
    assert_eq!(screen[0], " › Write hello into hello.txt and print it.");
    assert!(text.contains("── turn 1  0 files"), "{text}");
    assert!(text.contains("● write_file hello.txt"), "{text}");
    assert!(text.contains("⎿   1  hello"), "{text}");
    assert!(text.contains("● bash $ "), "{text}");
    assert!(text.contains("● completed"), "{text}");
    assert!(text.contains("Wrote hello.txt."), "{text}");
    assert!(
        text.lines()
            .last()
            .is_some_and(|line| line.contains("run <run>")),
        "{text}"
    );
    assert!(!text.contains(" · "), "{text}");
    Ok(())
}

#[test]
fn live_card_streams_source_and_working_strip() -> Result<(), String> {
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
    let ctx = Ctx::new(dark(), 64, 0.0, false);
    let card_rows = draw(live_item(current, ctx), 64);
    assert!(
        card_rows[0].contains("● write_file hello.txt"),
        "{card_rows:?}"
    );
    assert!(card_rows[1].contains("⎿   1  hello"), "{card_rows:?}");

    let strip = working(&state, true, 1400.0, 64, 160.0, dark()).expect("working strip");
    let strip_text = strip.to_string();
    assert!(strip_text.contains("1.4s"), "{strip_text}");
    assert!(strip_text.contains("ctrl+c cancel"), "{strip_text}");
    assert!(!strip_text.contains(" · "), "{strip_text}");
    Ok(())
}

#[test]
fn approval_form_renders_inside_composer_box_and_supports_navigation_and_hotkeys() {
    let mut app = App::new(dark());
    let t0 = Instant::now();
    let args = json!({"command": "cargo test"})
        .as_object()
        .cloned()
        .expect("JSON object");
    app.update_at(
        Update::Session(SessionEvent::Permission {
            tool: "bash".into(),
            args,
        }),
        t0,
    );
    let screen = draw_app(&mut app, 76, 20, t0);
    let text = screen.join("\n");
    assert!(text.contains("╭─ permission "), "{text}");
    assert!(text.contains("● Allow bash cargo test?"), "{text}");
    assert!(text.contains("› 1. Allow once"), "{text}");
    assert!(text.contains("  2. Always allow bash"), "{text}");
    assert!(text.contains("  3. Deny"), "{text}");
    assert!(
        text.contains("↑↓ select   1-3 choose   enter confirm   esc deny"),
        "{text}"
    );
    assert!(text.contains("awaiting approval"), "{text}");

    assert_eq!(app.handle_key(key(KeyCode::Char('y')), t0), None);
    app.mark_drawn(t0);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('y')), t0 + Duration::from_millis(100)),
        None
    );

    let ready = t0 + Duration::from_millis(500);
    assert_eq!(app.handle_key(key(KeyCode::Down), ready), None);
    let moved = draw_app(&mut app, 76, 20, ready).join("\n");
    assert!(moved.contains("› 2. Always allow bash"), "{moved}");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter), ready),
        Some(Command::Answer(Answer::Always))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('1')), ready),
        Some(Command::Answer(Answer::Allow))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('3')), ready),
        Some(Command::Answer(Answer::Deny))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('y')), ready),
        Some(Command::Answer(Answer::Allow))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('a')), ready),
        Some(Command::Answer(Answer::Always))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('n')), ready),
        Some(Command::Answer(Answer::Deny))
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Esc), ready),
        Some(Command::Answer(Answer::Deny))
    );
}

#[test]
fn diff_emphasis_and_ctrl_o_expand_toggle() {
    let before = "ctx1\nctx2\nlet val = 1;\nmid1\nmid2\nmid3\nmid4\nmid5\nold_tail\n";
    let after = "ctx1\nctx2\nlet val = 99;\nmid1\nmid2\nmid3\nmid4\nmid5\nnew_tail\n";
    let hunk = diff_lines(before, after, 2);
    let item = Item::Tool(ToolItem {
        status: ToolStatus::Done,
        tool: "edit_file".to_owned(),
        target: "src/lib.rs".to_owned(),
        body: Some(Body::Diff { hunk }),
        started_ms: 0,
        duration_ms: Some(150),
        requests: 2,
        exit_code: None,
        host: false,
    });

    let theme = dark();
    let compact = transcript_lines(std::slice::from_ref(&item), Ctx::new(theme, 80, 0.0, false));
    let compact_text: Vec<String> = compact.iter().map(ToString::to_string).collect();
    assert!(compact_text[0].contains("+2 −2"), "{compact_text:?}");
    assert!(
        compact_text.iter().any(|l| l.contains("───")),
        "{compact_text:?}"
    );
    assert!(
        !compact_text.iter().any(|l| l.contains("ctx1")),
        "{compact_text:?}"
    );
    assert!(
        compact[1].spans.iter().any(|s| {
            s.content == "1"
                && s.style.add_modifier.contains(Modifier::REVERSED)
                && s.style.fg == theme.fg(Role::DiffRemovedEmphasis)
        }),
        "{:?}",
        compact[1]
    );
    assert!(
        compact[2].spans.iter().any(|s| {
            s.content == "99"
                && s.style.add_modifier.contains(Modifier::REVERSED)
                && s.style.fg == theme.fg(Role::DiffAddedEmphasis)
        }),
        "{:?}",
        compact[2]
    );

    let mut app = App::new(theme);
    app.transcript.items.push(item);
    let t0 = Instant::now();
    let before_toggle = draw_app(&mut app, 80, 24, t0).join("\n");
    assert!(!before_toggle.contains("calls expanded"), "{before_toggle}");
    assert!(!before_toggle.contains("ctx1"), "{before_toggle}");

    assert_eq!(app.handle_key(ctrl('o'), t0), None);
    assert!(app.expanded());
    let after_toggle = draw_app(&mut app, 80, 24, t0).join("\n");
    assert!(after_toggle.contains("calls expanded"), "{after_toggle}");
    assert!(after_toggle.contains("ctx1"), "{after_toggle}");

    let many: String = (0..12).map(|i| format!("line {i}\n")).collect();
    let long_diff = Item::Tool(ToolItem {
        status: ToolStatus::Done,
        tool: "edit_file".to_owned(),
        target: "big.txt".to_owned(),
        body: Some(Body::Diff {
            hunk: diff_lines("", &many, 2),
        }),
        started_ms: 0,
        duration_ms: None,
        requests: 0,
        exit_code: None,
        host: false,
    });
    let long_lines = transcript_lines(
        std::slice::from_ref(&long_diff),
        Ctx::new(theme, 80, 0.0, false),
    );
    assert_eq!(long_lines.len(), 10);
    assert_eq!(long_lines[9].to_string(), "   +4 more lines");
}

#[test]
fn fullscreen_renders_welcome_popup_notice_and_scrollback() {
    let mut app = App::new(dark());
    let t0 = Instant::now();
    app.update_at(
        Update::Meta(SessionMeta {
            version: "0.4.0".to_owned(),
            model: "typesafe/jev-v1".to_owned(),
            workspace: "/tmp/jev-project".to_owned(),
            branch: Some("main".to_owned()),
            permissions: "ask".to_owned(),
            replay: None,
        }),
        t0,
    );
    app.update_at(
        Update::Notice {
            text: "saved".to_owned(),
            error: false,
        },
        t0,
    );

    let idle = draw_app(&mut app, 88, 22, t0).join("\n");
    assert!(idle.contains("jev-code 0.4.0"), "{idle}");
    assert!(idle.contains("/help"), "{idle}");
    assert!(idle.contains("ctrl+o expand"), "{idle}");
    assert!(idle.contains("╭"), "{idle}");
    assert!(idle.contains("╰"), "{idle}");
    assert!(idle.contains("saved"), "{idle}");
    assert!(idle.contains("› █describe a task, or /help"), "{idle}");
    assert!(idle.contains("typesafe/jev-v1"), "{idle}");

    assert_eq!(app.handle_key(key(KeyCode::Char('/')), t0), None);
    let with_popup = draw_app(&mut app, 88, 22, t0).join("\n");
    assert!(with_popup.contains("› /help"), "{with_popup}");
    assert_eq!(app.composer.popup_lines(88, dark()).len(), POPUP_ROWS);

    assert_eq!(app.handle_key(key(KeyCode::Esc), t0), None);
    assert_eq!(
        app.handle_key(ctrl('c'), t0),
        Some(Command::Interrupt { draft: true })
    );
    assert!(app.composer.is_empty());

    for i in 0..30 {
        app.update_at(Update::Note(format!("log entry {i}"), Tone::Plain), t0);
    }
    let _ = draw_app(&mut app, 88, 20, t0);
    assert_eq!(app.handle_key(key(KeyCode::PageUp), t0), None);
    assert!(app.scroll_offset() > 0);
    let scrolled = draw_app(&mut app, 88, 20, t0).join("\n");
    assert!(scrolled.contains("rows below"), "{scrolled}");
    assert!(scrolled.contains("latest (end)"), "{scrolled}");

    assert_eq!(app.handle_key(key(KeyCode::End), t0), None);
    assert_eq!(app.scroll_offset(), 0);
}

#[test]
fn inline_mode_prints_finished_items_once_and_renders_viewport() -> Result<(), String> {
    let mut app = App::with_mode(mono(), ScreenMode::Inline);
    for event in events()? {
        app.update(Update::Harness(Box::new(event)));
    }
    let first = app.printable(70);
    assert!(first.len() > 8);
    assert!(app.printable(70).is_empty());

    let t0 = Instant::now();
    let inline = draw_app(&mut app, 70, 8, t0).join("\n");
    assert!(inline.contains("╭"), "{inline}");
    assert!(inline.contains("› █"), "{inline}");
    assert!(!inline.contains("describe a task"), "{inline}");
    assert!(inline.contains("╰"), "{inline}");
    Ok(())
}

#[test]
fn ascii_tier_and_narrow_width_have_zero_unicode_leaks() -> Result<(), String> {
    let theme = Theme::new(ColorTier::Ansi16, GlyphTier::Ascii);
    let t0 = Instant::now();
    let mut app = App::new(theme);
    app.update_at(
        Update::Meta(SessionMeta {
            version: "0.4.0".to_owned(),
            model: "typesafe/jev-v1".to_owned(),
            workspace: "/tmp/demo-workspace".to_owned(),
            branch: Some("main".to_owned()),
            permissions: "ask".to_owned(),
            replay: None,
        }),
        t0,
    );

    for (w, h) in [(80, 22), (40, 14), (24, 12), (10, 12)] {
        let banner_screen = draw_app(&mut app, w, h, t0).join("\n");
        assert!(banner_screen.is_ascii(), "banner {w}x{h}:\n{banner_screen}");
    }

    for event in events()? {
        app.update_at(Update::Harness(Box::new(event)), t0);
    }
    app.update_at(Update::Trace(2), t0);
    app.transcript.items.push(Item::Tool(ToolItem {
        status: ToolStatus::Done,
        tool: "edit_file".to_owned(),
        target: "a.rs".to_owned(),
        body: Some(Body::Diff {
            hunk: diff_lines("a\nb\n1\n2\n3\n4\nc\n", "a\nB\n1\n2\n3\n4\nC\n", 1),
        }),
        started_ms: 0,
        duration_ms: Some(200),
        requests: 1,
        exit_code: None,
        host: false,
    }));

    let transcript_screen = draw_app(&mut app, 32, 24, t0).join("\n");
    assert!(
        transcript_screen.is_ascii(),
        "transcript:\n{transcript_screen}"
    );
    assert!(!transcript_screen.contains(" · "), "{transcript_screen}");

    let _ = app.handle_key(key(KeyCode::PageUp), t0);
    app.update_at(
        Update::Notice {
            text: "a · b → c".to_owned(),
            error: false,
        },
        t0,
    );
    let scrolled = draw_app(&mut app, 48, 18, t0).join("\n");
    assert!(scrolled.is_ascii(), "scrolled:\n{scrolled}");

    let _ = app.handle_key(key(KeyCode::End), t0);
    let _ = app.handle_key(key(KeyCode::Char('/')), t0);
    let popup_screen = draw_app(&mut app, 48, 18, t0).join("\n");
    assert!(popup_screen.is_ascii(), "popup:\n{popup_screen}");

    let args = json!({"command": "cargo test"})
        .as_object()
        .cloned()
        .expect("JSON object");
    app.update_at(
        Update::Session(SessionEvent::Permission {
            tool: "bash".into(),
            args,
        }),
        t0,
    );
    let approval_screen = draw_app(&mut app, 60, 20, t0).join("\n");
    assert!(approval_screen.is_ascii(), "approval:\n{approval_screen}");
    assert!(
        approval_screen.contains("^v select   1-3 choose   enter confirm   esc deny"),
        "{approval_screen}"
    );
    Ok(())
}

#[test]
fn welcome_banner_is_typographic_and_free_of_halfblock_glyphs() {
    let t0 = Instant::now();
    let meta = SessionMeta {
        version: "0.5.1".to_owned(),
        model: "typesafe/jev-v1".to_owned(),
        workspace: "/tmp/jev-project".to_owned(),
        branch: Some("main".to_owned()),
        permissions: "ask".to_owned(),
        replay: None,
    };

    for theme in [
        dark(),
        mono(),
        Theme::new(ColorTier::Ansi16, GlyphTier::Ascii),
    ] {
        let mut app = App::new(theme);
        app.update_at(Update::Meta(meta.clone()), t0);
        for (w, h) in [(80, 20), (80, 8), (40, 14), (24, 12), (10, 12)] {
            let screen = draw_app(&mut app, w, h, t0);
            let banner: String = screen
                .iter()
                .take_while(|row| !row.starts_with('╭') && !row.starts_with('+'))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            assert!(banner.contains("jev-code"), "{w}x{h}:\n{banner}");
            assert!(
                !banner.contains('▀') && !banner.contains('▄') && !banner.contains('█'),
                "{w}x{h}:\n{banner}"
            );
            if w >= 80 {
                assert!(banner.contains("jev-code 0.5.1"), "{w}x{h}:\n{banner}");
                assert!(banner.contains("jev-v1"), "{w}x{h}:\n{banner}");
                assert!(
                    banner.contains("/help   ! shell   /show <path>   /trace   ctrl+o expand"),
                    "{w}x{h}:\n{banner}"
                );
            }
        }
    }

    let theme = dark();
    let mut app = App::new(theme);
    app.update_at(Update::Meta(meta), t0);
    let mut terminal =
        Terminal::new(TestBackend::new(80, 20)).unwrap_or_else(|never| match never {});
    let drawn = terminal.draw(|frame| app.render(frame, t0));
    assert!(drawn.is_ok());
    let buf = terminal.backend().buffer();
    let expected_fg = theme.fg(Role::AccentMagenta);
    for (idx, ch) in "jev-code".chars().enumerate() {
        let x = u16::try_from(idx + 1).unwrap_or(u16::MAX);
        let cell = buf.cell((x, 0));
        assert!(cell.is_some());
        if let Some(cell) = cell {
            assert_eq!(cell.symbol(), ch.to_string());
            assert_eq!(Some(cell.fg), expected_fg);
            assert!(cell.modifier.contains(Modifier::BOLD));
        }
    }
}
