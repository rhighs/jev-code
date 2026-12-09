use crate::layout::MIN_VIEWPORT;
use crate::link;
use ratatui::backend::{Backend as TerminalBackend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::crossterm::cursor::{Hide, MoveTo, Show};
use ratatui::crossterm::queue;
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType as CrosstermClearType, EndSynchronizedUpdate,
    disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Position, Size};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::fmt;
use std::io::{self, BufWriter, Stderr, Write};
use std::sync::{Mutex, Once};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    Fullscreen,
    Inline,
}

pub const BRACKETED_PASTE_ON: &str = "\x1b[?2004h";
pub const BRACKETED_PASTE_OFF: &str = "\x1b[?2004l";
pub const FOCUS_ON: &str = "\x1b[?1004h";
pub const FOCUS_OFF: &str = "\x1b[?1004l";
pub const ALT_SCREEN_ON: &str = "\x1b[?1049h";
pub const ALT_SCREEN_OFF: &str = "\x1b[?1049l";
pub const CURSOR_ON: &str = "\x1b[?25h";
pub const CURSOR_OFF: &str = "\x1b[?25l";

const MAX_CURSOR_REPORT_BYTES: usize = 32;

static ACTIVE: Mutex<Option<Setup>> = Mutex::new(None);
static HOOK: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub fullscreen: bool,
}

impl Setup {
    pub fn for_mode(mode: ScreenMode) -> Self {
        Self {
            bracketed_paste: true,
            focus_events: true,
            fullscreen: mode == ScreenMode::Fullscreen,
        }
    }

    pub fn startup(&self) -> String {
        let mut sequence = String::new();
        if self.fullscreen {
            sequence.push_str(ALT_SCREEN_ON);
        }
        if self.bracketed_paste {
            sequence.push_str(BRACKETED_PASTE_ON);
        }
        if self.focus_events {
            sequence.push_str(FOCUS_ON);
        }
        sequence.push_str(CURSOR_OFF);
        sequence
    }

    pub fn restore(&self) -> String {
        let mut sequence = String::from(CURSOR_ON);
        if self.focus_events {
            sequence.push_str(FOCUS_OFF);
        }
        if self.bracketed_paste {
            sequence.push_str(BRACKETED_PASTE_OFF);
        }
        if self.fullscreen {
            sequence.push_str(ALT_SCREEN_OFF);
        }
        sequence
    }
}

fn is_remote_with(get: &impl Fn(&str) -> Option<String>) -> bool {
    ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT", "MOSH_CONNECTION"]
        .into_iter()
        .any(|var| get(var).is_some_and(|value| !value.is_empty()))
}

fn is_dec_vt(term_lower: &str) -> bool {
    term_lower
        .strip_prefix("vt")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

pub fn supports_sync_update(get: &impl Fn(&str) -> Option<String>) -> bool {
    if is_remote_with(get) {
        return false;
    }
    if get("STY").is_some_and(|v| !v.is_empty())
        || get("ZELLIJ").is_some_and(|v| !v.is_empty())
        || get("ZELLIJ_SESSION_NAME").is_some_and(|v| !v.is_empty())
    {
        return false;
    }
    let term = get("TERM").unwrap_or_default();
    let term_lower = term.trim().to_ascii_lowercase();
    !(matches!(term_lower.as_str(), "dumb" | "linux" | "vt")
        || is_dec_vt(&term_lower)
        || term_lower.starts_with("screen"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Batch {
    Off,
    Armed,
    Open,
}

pub struct FrameBackend<W: Write> {
    inner: CrosstermBackend<W>,
    batch: Batch,
    frame_bytes: Vec<u8>,
    sync_update: bool,
    cursor_hidden: bool,
    restoring: bool,
    frame_size: Option<Size>,
    inline_origin: Option<Position>,
}

impl<W: Write> fmt::Debug for FrameBackend<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameBackend")
            .field("batch", &self.batch)
            .field("sync_update", &self.sync_update)
            .field("inline_origin", &self.inline_origin)
            .finish_non_exhaustive()
    }
}

impl<W: Write> FrameBackend<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            batch: Batch::Off,
            frame_bytes: Vec::new(),
            sync_update: true,
            cursor_hidden: false,
            restoring: false,
            frame_size: None,
            inline_origin: None,
        }
    }

    pub fn with_sync_update(mut self, sync_update: bool) -> Self {
        self.sync_update = sync_update;
        self
    }

    pub fn begin_frame(&mut self) {
        self.batch = Batch::Armed;
    }

    pub fn end_frame(&mut self) -> io::Result<()> {
        let open = self.batch == Batch::Open;
        self.batch = Batch::Off;
        if open {
            if self.sync_update {
                queue!(self.frame_bytes, EndSynchronizedUpdate)?;
            }
            self.inner.write_all(&self.frame_bytes)?;
            TerminalBackend::flush(&mut self.inner)?;
        }
        Ok(())
    }

    fn output(&mut self) -> CrosstermBackend<&mut dyn Write> {
        if self.batch == Batch::Open {
            CrosstermBackend::new(&mut self.frame_bytes)
        } else {
            CrosstermBackend::new(&mut self.inner)
        }
    }

    fn draw_links(&mut self, cells: Vec<(u16, u16, &Cell)>) -> io::Result<()> {
        let mut output = self.output();
        let mut run: Vec<(u16, u16, Cell)> = Vec::new();
        let mut open: Option<String> = None;
        for (x, y, cell) in cells {
            let (text, url) = link::split(cell.symbol());
            if url != open {
                output.draw(run.iter().map(|(x, y, cell)| (*x, *y, cell)))?;
                run.clear();
                write!(output, "\x1b]8;;{}\x1b\\", url.as_deref().unwrap_or(""))?;
                open = url;
            }
            let mut cell = cell.clone();
            cell.set_symbol(text);
            run.push((x, y, cell));
        }
        output.draw(run.iter().map(|(x, y, cell)| (*x, *y, cell)))?;
        if open.is_some() {
            write!(output, "\x1b]8;;\x1b\\")?;
        }
        Ok(())
    }

    fn open(&mut self) -> io::Result<()> {
        if self.batch == Batch::Armed {
            self.frame_bytes.clear();
            self.batch = Batch::Open;
            if self.sync_update {
                queue!(self.frame_bytes, BeginSynchronizedUpdate)?;
            }
        }
        Ok(())
    }
}

fn crossterm_clear_type(clear_type: ClearType) -> CrosstermClearType {
    match clear_type {
        ClearType::All => CrosstermClearType::All,
        ClearType::AfterCursor => CrosstermClearType::FromCursorDown,
        ClearType::BeforeCursor => CrosstermClearType::FromCursorUp,
        ClearType::CurrentLine => CrosstermClearType::CurrentLine,
        ClearType::UntilNewLine => CrosstermClearType::UntilNewLine,
    }
}

impl<W: Write> TerminalBackend for FrameBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let cells: Vec<(u16, u16, &Cell)> = content.collect();
        if cells.is_empty() {
            return Ok(());
        }
        self.open()?;
        if !cells.iter().any(|(_, _, cell)| link::marked(cell.symbol())) {
            return self.output().draw(cells.into_iter());
        }
        self.draw_links(cells)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        if n == 0 {
            return Ok(());
        }
        self.open()?;
        let line_feed = if self.batch == Batch::Open {
            "\x1bD"
        } else {
            "\n"
        };
        let mut output = self.output();
        for _ in 0..n {
            queue!(output, Print(line_feed))?;
        }
        self.flush()
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        if self.cursor_hidden {
            return Ok(());
        }
        self.open()?;
        if self.batch == Batch::Open {
            queue!(self.frame_bytes, Hide)?;
        } else {
            self.inner.hide_cursor()?;
        }
        self.cursor_hidden = true;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        if !self.restoring {
            self.open()?;
            if self.batch == Batch::Open {
                queue!(self.frame_bytes, Show)?;
            } else {
                self.inner.show_cursor()?;
            }
        }
        self.cursor_hidden = false;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        if let Some(origin) = self.inline_origin {
            return Ok(origin);
        }
        if self.batch == Batch::Open {
            self.end_frame()?;
            self.begin_frame();
        } else {
            TerminalBackend::flush(&mut self.inner)?;
        }
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.open()?;
        let position = position.into();
        if self.batch == Batch::Open {
            queue!(self.frame_bytes, MoveTo(position.x, position.y))
        } else {
            self.inner.set_cursor_position(position)
        }
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.open()?;
        if self.batch == Batch::Open {
            return queue!(self.frame_bytes, Clear(crossterm_clear_type(clear_type)));
        }
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.frame_size.map_or_else(|| self.inner.size(), Ok)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.batch != Batch::Off {
            return Ok(());
        }
        TerminalBackend::flush(&mut self.inner)
    }
}

#[cfg(unix)]
fn cursor_position(stderr: &mut Stderr) -> io::Result<Position> {
    use rustix::fs;
    use rustix::fs::Mode;
    use rustix::fs::OFlags;

    let mut tty = std::fs::File::from(fs::open(
        "/dev/tty",
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    stderr.write_all(b"\x1b[6n")?;
    stderr.flush()?;
    read_cursor_report(&mut tty, std::time::Duration::from_secs(2))
}

#[cfg(not(unix))]
fn cursor_position(_stderr: &mut Stderr) -> io::Result<Position> {
    ratatui::crossterm::cursor::position().map(Position::from)
}

#[cfg(unix)]
fn read_cursor_report(
    reader: &mut impl io::Read,
    timeout: std::time::Duration,
) -> io::Result<Position> {
    use std::time::Duration;
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    let mut report = Vec::with_capacity(MAX_CURSOR_REPORT_BYTES);
    let mut byte = [0];
    while Instant::now() < deadline {
        match reader.read(&mut byte) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(_) => {
                if byte[0] == 0x1b || report.len() == MAX_CURSOR_REPORT_BYTES {
                    report.clear();
                }
                if byte[0] == 0x1b || !report.is_empty() {
                    report.push(byte[0]);
                }
                if byte[0] == b'R' {
                    if let Some(position) = parse_cursor_report(&report) {
                        return Ok(position);
                    }
                    report.clear();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "The cursor position could not be read within a normal duration",
    ))
}

#[cfg(unix)]
fn parse_cursor_report(report: &[u8]) -> Option<Position> {
    let report = std::str::from_utf8(report).ok()?;
    let (row, column) = report
        .strip_prefix("\x1b[")?
        .strip_suffix('R')?
        .split_once(';')?;
    let row = row.parse::<u16>().ok()?.checked_sub(1)?;
    let column = column.parse::<u16>().ok()?.checked_sub(1)?;
    Some(Position::new(column, row))
}

pub type ScreenTerminal = Terminal<FrameBackend<BufWriter<Stderr>>>;

pub struct Session {
    terminal: ScreenTerminal,
    mode: ScreenMode,
    setup: Setup,
    height: u16,
    size: Size,
    restored: bool,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("mode", &self.mode)
            .field("height", &self.height)
            .field("size", &self.size)
            .field("restored", &self.restored)
            .finish_non_exhaustive()
    }
}

impl Session {
    pub fn start(mode: ScreenMode) -> io::Result<Self> {
        arm_panic_hook();
        enable_raw_mode()?;
        let setup = Setup::for_mode(mode);
        set_active(Some(setup));
        let started = Self::open(mode, setup);
        if started.is_err() {
            restore_active();
        }
        started
    }

    fn open(mode: ScreenMode, setup: Setup) -> io::Result<Self> {
        let mut stderr = io::stderr();
        stderr.write_all(setup.startup().as_bytes())?;
        stderr.flush()?;
        let (width, height) = ratatui::crossterm::terminal::size()?;
        let size = Size::new(width.max(1), height.max(1));
        let (terminal, view_height) = match mode {
            ScreenMode::Fullscreen => {
                let mut terminal = Self::build_terminal(mode, size, size.height, None)?;
                terminal.backend_mut().cursor_hidden = true;
                terminal.clear()?;
                (terminal, size.height)
            }
            ScreenMode::Inline => {
                let origin = cursor_position(&mut stderr)?;
                let view_height = MIN_VIEWPORT.min(size.height).max(1);
                let mut terminal = Self::build_terminal(mode, size, view_height, Some(origin))?;
                terminal.backend_mut().cursor_hidden = true;
                (terminal, view_height)
            }
        };
        let mut session = Self {
            terminal,
            mode,
            setup,
            height: view_height,
            size,
            restored: false,
        };
        session.cache_origin();
        Ok(session)
    }

    fn build_terminal(
        mode: ScreenMode,
        size: Size,
        height: u16,
        origin: Option<Position>,
    ) -> io::Result<ScreenTerminal> {
        let sync = supports_sync_update(&|name| std::env::var(name).ok());
        let mut backend = FrameBackend::new(BufWriter::with_capacity(64 * 1024, io::stderr()))
            .with_sync_update(sync);
        backend.frame_size = Some(size);
        let viewport = match mode {
            ScreenMode::Fullscreen => {
                backend.inline_origin = Some(Position::ORIGIN);
                Viewport::Fullscreen
            }
            ScreenMode::Inline => {
                backend.inline_origin = origin;
                Viewport::Inline(height)
            }
        };
        Terminal::with_options(backend, TerminalOptions { viewport })
    }

    fn cache_origin(&mut self) {
        if self.mode == ScreenMode::Inline {
            let area = self.terminal.get_frame().area();
            self.terminal.backend_mut().inline_origin = Some(Position::new(0, area.y));
        }
    }

    pub fn mode(&self) -> ScreenMode {
        self.mode
    }

    pub fn read_size(&self) -> io::Result<Size> {
        let size = self.terminal.backend().inner.size()?;
        Ok(Size::new(size.width.max(1), size.height.max(1)))
    }

    pub fn terminal(&mut self) -> &mut ScreenTerminal {
        self.cache_origin();
        &mut self.terminal
    }

    pub fn begin_frame(&mut self, size: Size, inline_height: u16) -> io::Result<()> {
        match self.mode {
            ScreenMode::Fullscreen => {
                if size != self.size {
                    let mut next = Self::build_terminal(self.mode, size, size.height, None)?;
                    self.terminal.backend_mut().restoring = true;
                    next.backend_mut().cursor_hidden = self.terminal.backend().cursor_hidden;
                    self.terminal = next;
                    self.size = size;
                    self.height = size.height;
                    self.terminal.backend_mut().begin_frame();
                    self.terminal.backend_mut().clear()?;
                } else {
                    self.terminal.backend_mut().begin_frame();
                }
                Ok(())
            }
            ScreenMode::Inline => {
                self.resize_inline(size, inline_height)?;
                self.terminal.backend_mut().begin_frame();
                Ok(())
            }
        }
    }

    pub fn end_frame(&mut self) -> io::Result<()> {
        self.terminal.backend_mut().end_frame()
    }

    pub fn force_redraw(&mut self) -> io::Result<()> {
        let size = self.read_size()?;
        match self.mode {
            ScreenMode::Fullscreen => {
                let mut next = Self::build_terminal(self.mode, size, size.height, None)?;
                self.terminal.backend_mut().restoring = true;
                next.backend_mut().cursor_hidden = self.terminal.backend().cursor_hidden;
                self.terminal = next;
                self.size = size;
                self.height = size.height;
                self.terminal.clear()
            }
            ScreenMode::Inline => {
                self.terminal.clear()?;
                self.resize_inline(size, self.height)
            }
        }
    }

    fn resize_inline(&mut self, size: Size, height: u16) -> io::Result<()> {
        self.cache_origin();
        let height = height.max(MIN_VIEWPORT).min(size.height).max(1);
        if height == self.height && size == self.size {
            return Ok(());
        }
        let area = self.terminal.get_frame().area();
        let bottom = area.y.saturating_add(area.height);
        let grow = height.saturating_sub(area.height);
        let room = size.height.saturating_sub(bottom);
        if grow > room {
            self.terminal.insert_before(grow - room, |_| {})?;
            self.cache_origin();
        }
        let area = self.terminal.get_frame().area();
        let top = area
            .y
            .saturating_add(area.height)
            .saturating_sub(height)
            .min(size.height.saturating_sub(height));
        self.terminal.clear()?;
        self.terminal.set_cursor_position((0, top))?;
        let mut next = Self::build_terminal(
            ScreenMode::Inline,
            size,
            height,
            Some(Position::new(0, top)),
        )?;
        self.terminal.backend_mut().restoring = true;
        next.backend_mut().cursor_hidden = self.terminal.backend().cursor_hidden;
        self.terminal = next;
        self.height = height;
        self.size = size;
        self.cache_origin();
        Ok(())
    }

    pub fn print(&mut self, lines: Vec<Line<'static>>) -> io::Result<()> {
        if self.mode != ScreenMode::Inline || lines.is_empty() {
            return Ok(());
        }
        let size = self.read_size()?;
        self.resize_inline(size, self.height)?;
        let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
        self.terminal.insert_before(rows, |buffer| {
            Paragraph::new(lines).render(buffer.area, buffer);
        })?;
        self.cache_origin();
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.close()
    }

    fn close(&mut self) -> io::Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        self.terminal.backend_mut().restoring = true;
        let result = (|| {
            let _ = self.terminal.backend_mut().end_frame();
            if self.mode == ScreenMode::Inline {
                self.terminal.clear()?;
                let area = self.terminal.get_frame().area();
                self.terminal.set_cursor_position((0, area.y))?;
            }
            TerminalBackend::flush(self.terminal.backend_mut())
        })();
        restore_setup(self.setup);
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn set_active(setup: Option<Setup>) {
    match ACTIVE.lock() {
        Ok(mut guard) => *guard = setup,
        Err(poisoned) => *poisoned.into_inner() = setup,
    }
}

fn take_active() -> Option<Setup> {
    match ACTIVE.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

fn restore_active() {
    if let Some(setup) = take_active() {
        write_restore(setup);
    }
}

fn restore_setup(setup: Setup) {
    let active = take_active().unwrap_or(setup);
    write_restore(active);
}

fn write_restore(setup: Setup) {
    let mut stderr = io::stderr();
    let _ = stderr.write_all(setup.restore().as_bytes());
    let _ = stderr.flush();
    let _ = disable_raw_mode();
}

fn arm_panic_hook() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_active();
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::{
        ALT_SCREEN_OFF, ALT_SCREEN_ON, BRACKETED_PASTE_OFF, BRACKETED_PASTE_ON, CURSOR_OFF,
        CURSOR_ON, FOCUS_OFF, FOCUS_ON, FrameBackend, ScreenMode, Setup, supports_sync_update,
    };
    use crate::link;
    use ratatui::backend::Backend as TerminalBackend;
    use ratatui::buffer::Cell;

    #[test]
    fn setup_emits_balanced_fullscreen_and_inline_sequences() {
        let full = Setup::for_mode(ScreenMode::Fullscreen);
        assert_eq!(
            full.startup(),
            format!("{ALT_SCREEN_ON}{BRACKETED_PASTE_ON}{FOCUS_ON}{CURSOR_OFF}")
        );
        assert_eq!(
            full.restore(),
            format!("{CURSOR_ON}{FOCUS_OFF}{BRACKETED_PASTE_OFF}{ALT_SCREEN_OFF}")
        );

        let inline = Setup::for_mode(ScreenMode::Inline);
        assert!(!inline.startup().contains(ALT_SCREEN_ON));
        assert!(!inline.restore().contains(ALT_SCREEN_OFF));
    }

    #[test]
    fn frame_backend_batches_dec_2026_and_osc_8_hyperlinks() -> std::io::Result<()> {
        let mut buf = Vec::new();
        {
            let mut backend = FrameBackend::new(&mut buf).with_sync_update(true);
            backend.begin_frame();
            let mut cell = Cell::default();
            cell.set_symbol(&link::mark("a", "https://example.com"));
            backend.draw(std::iter::once((0, 0, &cell)))?;
            backend.end_frame()?;
        }
        let out = String::from_utf8_lossy(&buf).into_owned();
        assert!(out.contains("\x1b[?2026h"), "{out:?}");
        assert!(out.contains("\x1b[?2026l"), "{out:?}");
        assert!(out.contains("\x1b]8;;https://example.com\x1b\\"), "{out:?}");
        assert!(out.contains("\x1b]8;;\x1b\\"), "{out:?}");
        Ok(())
    }

    #[test]
    fn sync_update_disables_for_remote_or_dumb_terminals() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert!(supports_sync_update(&env(&[("TERM", "xterm-256color")])));
        assert!(!supports_sync_update(&env(&[("SSH_TTY", "/dev/pts/1")])));
        assert!(!supports_sync_update(&env(&[("TERM", "dumb")])));
        assert!(!supports_sync_update(&env(&[("ZELLIJ", "1")])));
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::{parse_cursor_report, read_cursor_report};
    use ratatui::layout::Position;
    use std::io;
    use std::time::{Duration, Instant};

    #[test]
    fn cursor_reports_use_zero_based_coordinates_and_skip_noise() -> io::Result<()> {
        for (report, position) in [
            (b"\x1b[1;1R".as_slice(), Position::ORIGIN),
            (b"x\x1b[0;2R\x1b[24;80R".as_slice(), Position::new(79, 23)),
            (b"\x1b[65535;65535R".as_slice(), Position::new(65534, 65534)),
        ] {
            assert_eq!(
                read_cursor_report(&mut &report[..], Duration::from_secs(1))?,
                position
            );
        }
        for report in [
            b"\x1b[0;1R".as_slice(),
            b"\x1b[1;0R",
            b"\x1b[65536;2R",
            b"\x1b[1;2;3R",
        ] {
            assert_eq!(parse_cursor_report(report), None);
        }
        Ok(())
    }

    #[test]
    fn cursor_report_stops_before_following_keys() -> io::Result<()> {
        let mut input = b"typed keys\x1b[A\x1b[3;4R/exit\r".as_slice();
        assert_eq!(
            read_cursor_report(&mut input, Duration::from_secs(1))?,
            Position::new(3, 2)
        );
        assert_eq!(input, b"/exit\r");
        Ok(())
    }

    #[test]
    fn cursor_report_timeout_matches_crossterm_without_blocking() {
        struct Pending;

        impl io::Read for Pending {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }

        let started = Instant::now();
        let result = read_cursor_report(&mut Pending, Duration::from_millis(20));
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::Other)
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
