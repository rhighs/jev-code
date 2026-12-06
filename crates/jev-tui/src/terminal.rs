use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::io::{self, Stderr, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MIN_VIEWPORT: u16 = 4;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK: Once = Once::new();

pub type Backend = CrosstermBackend<Stderr>;

pub struct Session {
    terminal: Terminal<Backend>,
    height: u16,
    restored: bool,
}

impl Session {
    pub fn start(height: u16) -> io::Result<Self> {
        arm_panic_hook();
        enable_raw_mode()?;
        ACTIVE.store(true, Ordering::SeqCst);
        let started = Self::open(height);
        if started.is_err() {
            restore();
        }
        started
    }

    fn open(height: u16) -> io::Result<Self> {
        let mut stderr = io::stderr();
        execute!(stderr, EnableBracketedPaste)?;
        let height = height.max(MIN_VIEWPORT);
        let terminal = Terminal::with_options(
            CrosstermBackend::new(stderr),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )?;
        Ok(Self {
            terminal,
            height,
            restored: false,
        })
    }

    pub fn terminal(&mut self) -> &mut Terminal<Backend> {
        &mut self.terminal
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn resize(&mut self, height: u16) -> io::Result<()> {
        let height = height.max(MIN_VIEWPORT);
        if height == self.height {
            return Ok(());
        }
        let size = self.terminal.size()?;
        let height = height.min(size.height);
        let area = self.terminal.get_frame().area();
        let bottom = area.y.saturating_add(area.height);
        let grow = height.saturating_sub(area.height);
        let room = size.height.saturating_sub(bottom);
        if grow > room {
            self.terminal.insert_before(grow - room, |_| {})?;
        }
        let area = self.terminal.get_frame().area();
        let top = area
            .y
            .saturating_add(area.height)
            .saturating_sub(height)
            .min(size.height.saturating_sub(height));
        self.terminal
            .resize(Rect::new(0, top, size.width, height))?;
        self.height = height;
        Ok(())
    }

    pub fn print(&mut self, lines: Vec<Line<'static>>) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        self.terminal.insert_before(rows, |buffer| {
            Paragraph::new(lines).render(buffer.area, buffer);
        })
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.close()
    }

    fn close(&mut self) -> io::Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        self.terminal.clear()?;
        self.terminal.show_cursor()?;
        let area = self.terminal.get_frame().area();
        self.terminal.set_cursor_position((0, area.y))?;
        restore();
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut stderr = io::stderr();
    let _ = execute!(
        stderr,
        DisableBracketedPaste,
        ratatui::crossterm::cursor::Show
    );
    let _ = stderr.flush();
    let _ = disable_raw_mode();
}

fn arm_panic_hook() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
    });
}
