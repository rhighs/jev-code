use crate::approval::{self, Answer};
use crate::composer::{self, Composer, Input};
use crate::render::{self, Ctx, LIVE_LINES};
use crate::terminal::Session;
use crate::theme::Theme;
use jev_core::transcript::{SessionEvent, Tone, Transcript};
use jev_core::types::HarnessEvent;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use std::io;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(80);
const HINT: &str = "describe a task, or /help";

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Harness(Box<HarnessEvent>),
    Session(SessionEvent),
    Note(String, Tone),
    Running(bool),
    Trace(usize),
    StartRun,
    Clear,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Submit(String),
    Answer(Answer),
    Interrupt { draft: bool },
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub lines: Vec<Line<'static>>,
    pub cursor: (u16, u16),
}

#[derive(Debug)]
pub struct App {
    pub transcript: Transcript,
    pub composer: Composer,
    theme: Theme,
    printed: usize,
    running: bool,
    closed: bool,
    frame: usize,
}

impl App {
    pub fn new(theme: Theme) -> Self {
        Self {
            transcript: Transcript::new(),
            composer: Composer::new(),
            theme,
            printed: 0,
            running: false,
            closed: false,
            frame: 0,
        }
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    fn animating(&self) -> bool {
        self.running || self.transcript.live.is_some()
    }

    pub fn tick(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    pub fn update(&mut self, update: Update) {
        match update {
            Update::Harness(event) => {
                let mut earlier = if matches!(event.body, jev_core::types::EventBody::Start(_)) {
                    std::mem::take(&mut self.transcript.items)
                } else {
                    Vec::new()
                };
                self.transcript.apply(&event);
                if !earlier.is_empty() {
                    earlier.append(&mut self.transcript.items);
                    self.transcript.items = earlier;
                }
            }
            Update::Session(event) => self.transcript.apply_session(&event),
            Update::Note(text, tone) => self.transcript.note(text, tone),
            Update::Running(running) => self.running = running,
            Update::Trace(count) => self.transcript.trace(count),
            Update::StartRun => {
                let items = std::mem::take(&mut self.transcript.items);
                let files = std::mem::take(&mut self.transcript.files);
                self.transcript = Transcript {
                    items,
                    files,
                    ..Transcript::default()
                };
            }
            Update::Clear => {
                self.transcript = Transcript::new();
                self.printed = 0;
            }
            Update::Close => self.closed = true,
        }
    }

    fn awaiting(&self) -> bool {
        approval::pending(self.transcript.live.as_ref()).is_some()
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                let draft = !self.composer.is_empty();
                self.composer.clear();
                return Some(Command::Interrupt { draft });
            }
            KeyCode::Char('d') if ctrl && self.composer.is_empty() => return Some(Command::Exit),
            _ => {}
        }
        if self.awaiting()
            && self.composer.is_empty()
            && let Some(answer) = approval::answer(key)
        {
            return Some(Command::Answer(answer));
        }
        match self.composer.key(key) {
            Input::Submit(text) if text.trim().is_empty() => None,
            Input::Submit(text) => Some(Command::Submit(text)),
            Input::Edited | Input::Ignored => None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.composer.insert(text);
    }

    pub fn printable(&mut self, width: u16) -> Vec<Line<'static>> {
        let ctx = Ctx::new(self.theme, width);
        let fresh = &self.transcript.items[self.printed.min(self.transcript.items.len())..];
        self.printed = self.transcript.items.len();
        fresh
            .iter()
            .flat_map(|item| {
                let mut lines = render::item(item, ctx);
                lines.push(Line::default());
                lines
            })
            .collect()
    }

    pub fn screen(&self, width: u16) -> Screen {
        let ctx = Ctx::new(self.theme, width);
        let mut lines = Vec::new();
        if let Some(live) = &self.transcript.live {
            lines.extend(render::live(
                live,
                &self.transcript,
                ctx,
                LIVE_LINES,
                self.frame,
            ));
        }
        if let Some(live) = approval::pending(self.transcript.live.as_ref()) {
            lines.extend(approval::overlay(
                live,
                self.theme,
                ctx.width,
                !self.composer.is_empty(),
            ));
        }
        let label = composer::label(self.theme, self.running.then_some(self.frame));
        let view = self.composer.view(self.theme, width, label, HINT);
        let top = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        lines.extend(view.lines);
        Screen {
            lines,
            cursor: (view.cursor.0, top.saturating_add(view.cursor.1)),
        }
    }
}

pub fn run(theme: Theme, updates: &Receiver<Update>, commands: &Sender<Command>) -> io::Result<()> {
    let mut app = App::new(theme);
    let mut session = Session::start(crate::terminal::MIN_VIEWPORT)?;
    let mut last_tick = Instant::now();
    let mut last_size = session.terminal().size()?;
    let mut dirty = true;
    loop {
        let mut updated = false;
        loop {
            match updates.try_recv() {
                Ok(update) => {
                    app.update(update);
                    updated = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    app.closed = true;
                    break;
                }
            }
        }
        let size = session.terminal().size()?;
        if updated || size != last_size {
            dirty = true;
            last_size = size;
        }
        if updated {
            session.print(app.printable(size.width))?;
        }
        if app.closed() {
            break;
        }
        if dirty {
            let screen = app.screen(size.width);
            let rows = u16::try_from(screen.lines.len()).unwrap_or(u16::MAX);
            session.resize(rows)?;
            session.terminal().draw(|frame| {
                let area = frame.area();
                frame.render_widget(Paragraph::new(screen.lines), area);
                frame.set_cursor_position((
                    area.x.saturating_add(screen.cursor.0),
                    area.y
                        .saturating_add(screen.cursor.1.min(area.height.saturating_sub(1))),
                ));
            })?;
            dirty = false;
        }
        let wait = if app.animating() {
            TICK.saturating_sub(last_tick.elapsed())
        } else {
            TICK
        };
        if event::poll(wait)? {
            let command = match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    app.key(key)
                }
                Event::Paste(text) => {
                    dirty = true;
                    app.paste(&text);
                    None
                }
                Event::Resize(_, _) => {
                    dirty = true;
                    None
                }
                _ => None,
            };
            if let Some(command) = command {
                let exit = command == Command::Exit;
                if commands.send(command).is_err() || exit {
                    break;
                }
            }
        }
        if app.animating() {
            if last_tick.elapsed() >= TICK {
                app.tick();
                last_tick = Instant::now();
                dirty = true;
            }
        } else {
            last_tick = Instant::now();
        }
    }
    session.finish()
}
