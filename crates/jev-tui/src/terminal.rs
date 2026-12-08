use ratatui::Terminal;
use ratatui::TerminalOptions;
use ratatui::Viewport;
use ratatui::backend::Backend as TerminalBackend;
use ratatui::backend::ClearType;
use ratatui::backend::CrosstermBackend;
use ratatui::backend::WindowSize;
use ratatui::buffer::Cell;
use ratatui::crossterm::event::DisableBracketedPaste;
use ratatui::crossterm::event::EnableBracketedPaste;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::disable_raw_mode;
use ratatui::crossterm::terminal::enable_raw_mode;
use ratatui::layout::Position;
use ratatui::layout::Size;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use std::fmt;
use std::io;
use std::io::Stderr;
use std::io::Write;
use std::sync::Once;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub const MIN_VIEWPORT: u16 = 4;

const MAX_CURSOR_REPORT_BYTES: usize = 32;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK: Once = Once::new();

pub struct Backend {
    inner: CrosstermBackend<Stderr>,
    inline_origin: Position,
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backend")
            .field("inline_origin", &self.inline_origin)
            .finish_non_exhaustive()
    }
}

impl Backend {
    fn new(stderr: Stderr, inline_origin: Position) -> Self {
        Self {
            inner: CrosstermBackend::new(stderr),
            inline_origin,
        }
    }
}

impl TerminalBackend for Backend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.inline_origin)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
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

pub struct Session {
    terminal: Terminal<Backend>,
    height: u16,
    size: Size,
    restored: bool,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("height", &self.height)
            .field("size", &self.size)
            .field("restored", &self.restored)
            .finish_non_exhaustive()
    }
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
        let origin = cursor_position(&mut stderr)?;
        let backend = Backend::new(stderr, origin);
        let size = backend.size()?;
        let height = height.max(MIN_VIEWPORT).min(size.height);
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )?;
        let mut session = Self {
            terminal,
            height,
            size,
            restored: false,
        };
        session.cache_origin();
        Ok(session)
    }

    fn cache_origin(&mut self) {
        let area = self.terminal.get_frame().area();
        self.terminal.backend_mut().inline_origin = Position::new(0, area.y);
    }

    pub fn terminal(&mut self) -> &mut Terminal<Backend> {
        self.cache_origin();
        &mut self.terminal
    }

    pub fn resize(&mut self, height: u16) -> io::Result<()> {
        self.cache_origin();
        let size = self.terminal.size()?;
        let height = height.max(MIN_VIEWPORT).min(size.height);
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
        self.terminal = Terminal::with_options(
            Backend::new(io::stderr(), Position::new(0, top)),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )?;
        self.height = height;
        self.size = size;
        self.cache_origin();
        Ok(())
    }

    pub fn print(&mut self, lines: Vec<Line<'static>>) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        self.resize(self.height)?;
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
        let result = (|| {
            self.terminal.clear()?;
            self.terminal.show_cursor()?;
            let area = self.terminal.get_frame().area();
            self.terminal.set_cursor_position((0, area.y))
        })();
        restore();
        result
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use std::time::Instant;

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
