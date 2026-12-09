use crate::approval::{self, Action, Answer, ApprovalForm};
use crate::banner;
use crate::composer::{Composer, Input};
use crate::highlight;
use crate::layout::{self, COMPOSER_INSET, StatusInput, Viewport};
use crate::render::{self, Ctx};
use crate::terminal::{ScreenMode, Session};
use crate::theme::Theme;
use jev_core::transcript::{SessionEvent, Tone, Transcript};
use jev_core::types::{EventBody, HarnessEvent};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Rect, Size};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use std::io;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(33);
const WELCOME_TICK: Duration = Duration::from_millis(66);
const BLINK: Duration = Duration::from_millis(530);
const DRAW_GAP: Duration = Duration::from_millis(16);
const CHANNEL_POLL: Duration = Duration::from_millis(25);
const APPROVAL_GUARD: Duration = Duration::from_millis(300);
const NOTICE_TTL: Duration = Duration::from_secs(4);
const MAX_PROMPT_ROWS: u16 = 8;

const DEFAULT_HINT: &str = "describe a task, or /help";
const PASTE_HINT: &str = "paste multiline text; /end submits, /abort discards";
const REPLAY_HINT: &str = "/trace [n] or /exit";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionMeta {
    pub version: String,
    pub model: String,
    pub workspace: String,
    pub branch: Option<String>,
    pub permissions: String,
    pub replay: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Harness(Box<HarnessEvent>),
    Session(SessionEvent),
    Meta(SessionMeta),
    Notice { text: String, error: bool },
    Note(String, Tone),
    Trace(usize),
    StartRun,
    Clear,
    Running(bool),
    Paste(bool),
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Submit(String),
    Answer(Answer),
    Interrupt { draft: bool },
    Exit,
}

#[derive(Debug, Clone, Default)]
pub struct RequestGuard {
    head: Option<String>,
    until: Option<Instant>,
    undrawn: bool,
}

impl RequestGuard {
    pub fn watch(&mut self, head: Option<String>) {
        if head == self.head {
            return;
        }
        self.undrawn = head.is_some();
        self.until = None;
        self.head = head;
    }

    pub fn drawn(&mut self, now: Instant) {
        if self.undrawn {
            self.undrawn = false;
            self.until = Some(now + APPROVAL_GUARD);
        }
    }

    pub fn holds(&mut self, now: Instant) -> bool {
        if self.undrawn {
            return true;
        }
        let Some(until) = self.until else {
            return false;
        };
        if now >= until {
            self.until = None;
            return false;
        }
        self.until = Some(now + APPROVAL_GUARD);
        true
    }
}

#[derive(Debug, Clone, Default)]
pub struct Screen {
    pub tail: Vec<Line<'static>>,
    pub tail_from_top: bool,
    pub popup: Vec<Line<'static>>,
    pub live: Option<Line<'static>>,
    pub rule: Option<Line<'static>>,
    pub notice: Option<Line<'static>>,
    pub prompt: Vec<Line<'static>>,
    pub prompt_cursor: Option<usize>,
    pub status: Line<'static>,
}

#[derive(Debug, Clone)]
struct TransientNotice {
    text: String,
    error: bool,
    expires_at: Instant,
}

#[derive(Debug)]
pub struct App {
    pub transcript: Transcript,
    pub composer: Composer,
    pub meta: SessionMeta,
    theme: Theme,
    mode: ScreenMode,
    printed: usize,
    banner_printed: bool,
    running: bool,
    run_started: Option<Instant>,
    paste: bool,
    closed: bool,
    expanded: bool,
    scroll_offset: usize,
    last_tail_height: usize,
    last_total_rows: usize,
    banner_visible: bool,
    approval: Option<ApprovalForm>,
    approval_guard: RequestGuard,
    notice: Option<TransientNotice>,
    focused: bool,
    started_at: Instant,
    last_input: Instant,
    redraw: bool,
}

impl App {
    pub fn new(theme: Theme) -> Self {
        Self::with_mode(theme, ScreenMode::Fullscreen)
    }

    pub fn with_mode(theme: Theme, mode: ScreenMode) -> Self {
        let now = Instant::now();
        Self {
            transcript: Transcript::new(),
            composer: Composer::new(),
            meta: SessionMeta::default(),
            theme,
            mode,
            printed: 0,
            banner_printed: false,
            running: false,
            run_started: None,
            paste: false,
            closed: false,
            expanded: false,
            scroll_offset: 0,
            last_tail_height: 0,
            last_total_rows: 0,
            banner_visible: true,
            approval: None,
            approval_guard: RequestGuard::default(),
            notice: None,
            focused: true,
            started_at: now,
            last_input: now,
            redraw: false,
        }
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    pub fn mode(&self) -> ScreenMode {
        self.mode
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }

    pub fn focused(&self) -> bool {
        self.focused
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub fn set_focused(&mut self, focused: bool, now: Instant) {
        self.focused = focused;
        if focused {
            self.last_input = now;
        }
    }

    pub fn mark_drawn(&mut self, now: Instant) {
        self.approval_guard.drawn(now);
    }

    fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw)
    }

    fn now_ms(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0
    }

    fn elapsed_run_ms(&self, now: Instant) -> f64 {
        if let Some(started) = self.run_started {
            return now.saturating_duration_since(started).as_secs_f64() * 1000.0;
        }
        self.transcript.elapsed_ms as f64
    }

    pub fn caret_visible(&self, now: Instant) -> bool {
        if !self.focused || self.awaiting() {
            return false;
        }
        let elapsed = now.saturating_duration_since(self.last_input).as_millis();
        let period = BLINK.as_millis();
        if period == 0 {
            return true;
        }
        (elapsed / period).is_multiple_of(2)
    }

    fn time_until_blink(&self, now: Instant) -> Option<Duration> {
        if !self.focused || self.awaiting() {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.last_input);
        let period_ms = u64::try_from(BLINK.as_millis()).unwrap_or(530).max(1);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(0);
        let rem = period_ms - (elapsed_ms % period_ms);
        Some(Duration::from_millis(rem))
    }

    fn animation_cadence(&self) -> Option<Duration> {
        if !self.focused {
            return None;
        }
        if self.running || self.transcript.live.is_some() {
            return Some(TICK);
        }
        if self.banner_visible {
            return Some(WELCOME_TICK);
        }
        None
    }

    pub fn set_notice(&mut self, text: String, error: bool, now: Instant) {
        if text.trim().is_empty() {
            self.notice = None;
            return;
        }
        self.notice = Some(TransientNotice {
            text,
            error,
            expires_at: now + NOTICE_TTL,
        });
    }

    pub fn expire_notice(&mut self, now: Instant) -> bool {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| now >= notice.expires_at)
        {
            self.notice = None;
            return true;
        }
        false
    }

    fn time_until_notice_expiry(&self, now: Instant) -> Option<Duration> {
        let notice = self.notice.as_ref()?;
        Some(notice.expires_at.saturating_duration_since(now))
    }

    fn sync_approval(&mut self) {
        if let Some(live) = approval::pending(self.transcript.live.as_ref()) {
            let needs_new = self
                .approval
                .as_ref()
                .is_none_or(|form| !form.matches(live));
            if needs_new {
                self.approval = Some(ApprovalForm::new(live));
            }
            self.approval_guard.watch(Some(approval::key_for(live)));
        } else {
            self.approval = None;
            self.approval_guard.watch(None);
        }
    }

    pub fn awaiting(&self) -> bool {
        approval::pending(self.transcript.live.as_ref()).is_some()
    }

    pub fn update(&mut self, update: Update) {
        self.update_at(update, Instant::now());
    }

    pub fn update_at(&mut self, update: Update, now: Instant) {
        match update {
            Update::Harness(event) => {
                let is_end = matches!(event.body, EventBody::End(_));
                let mut earlier = if matches!(event.body, EventBody::Start(_)) {
                    std::mem::take(&mut self.transcript.items)
                } else {
                    Vec::new()
                };
                self.transcript.apply(&event);
                if !earlier.is_empty() {
                    earlier.append(&mut self.transcript.items);
                    self.transcript.items = earlier;
                }
                if is_end {
                    self.run_started = None;
                } else if self.run_started.is_none() && self.transcript.live.is_some() {
                    self.run_started = Some(now);
                }
                self.sync_approval();
            }
            Update::Session(event) => {
                self.transcript.apply_session(&event);
                self.sync_approval();
            }
            Update::Meta(meta) => self.meta = meta,
            Update::Notice { text, error } => self.set_notice(text, error, now),
            Update::Note(text, tone) => self.transcript.note(text, tone),
            Update::Trace(count) => self.transcript.trace(count),
            Update::StartRun => {
                let items = std::mem::take(&mut self.transcript.items);
                let files = std::mem::take(&mut self.transcript.files);
                self.transcript = Transcript {
                    items,
                    files,
                    ..Transcript::default()
                };
                self.run_started = Some(now);
                self.sync_approval();
            }
            Update::Clear => {
                self.transcript = Transcript::new();
                self.printed = 0;
                self.banner_printed = false;
                self.scroll_offset = 0;
                self.run_started = None;
                self.sync_approval();
            }
            Update::Running(running) => {
                self.running = running;
                if running {
                    if self.run_started.is_none() {
                        self.run_started = Some(now);
                    }
                } else {
                    self.run_started = None;
                }
            }
            Update::Paste(active) => self.paste = active,
            Update::Close => self.closed = true,
        }
    }

    fn max_scroll(&self) -> usize {
        self.last_total_rows.saturating_sub(self.last_tail_height)
    }

    fn page_step(&self) -> usize {
        self.last_tail_height.saturating_sub(2).max(1)
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Command> {
        self.dispatch_key(key, Instant::now(), false)
    }

    pub fn handle_key(&mut self, key: KeyEvent, now: Instant) -> Option<Command> {
        self.dispatch_key(key, now, true)
    }

    fn dispatch_key(&mut self, key: KeyEvent, now: Instant, guarded: bool) -> Option<Command> {
        self.last_input = now;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                let draft = !self.composer.is_empty();
                if !self.running && !self.awaiting() && draft {
                    self.composer.clear();
                }
                return Some(Command::Interrupt { draft });
            }
            KeyCode::Char('d') if ctrl && self.composer.is_empty() && !self.awaiting() => {
                return Some(Command::Exit);
            }
            KeyCode::Char('o') if ctrl => {
                self.expanded = !self.expanded;
                return None;
            }
            KeyCode::Char('l') if ctrl => {
                self.redraw = true;
                return None;
            }
            KeyCode::PageUp => {
                let step = self.page_step();
                let limit = self.max_scroll();
                if limit > 0 {
                    self.scroll_offset = self.scroll_offset.saturating_add(step).min(limit);
                } else {
                    self.scroll_offset = self.scroll_offset.saturating_add(step);
                }
                return None;
            }
            KeyCode::PageDown => {
                let step = self.page_step();
                self.scroll_offset = self.scroll_offset.saturating_sub(step);
                return None;
            }
            KeyCode::Home if ctrl || (self.composer.is_empty() && !self.awaiting()) => {
                self.scroll_offset = self.max_scroll();
                return None;
            }
            KeyCode::End if ctrl || (self.composer.is_empty() && !self.awaiting()) => {
                self.scroll_offset = 0;
                return None;
            }
            _ => {}
        }

        if self.awaiting() {
            if let Some(form) = &mut self.approval {
                match form.handle_key(key) {
                    Action::Moved | Action::Ignored => return None,
                    Action::Answer(ans) => {
                        if guarded && self.approval_guard.holds(now) {
                            return None;
                        }
                        return Some(Command::Answer(ans));
                    }
                }
            }
            return None;
        }

        match self.composer.key(key) {
            Input::Submit(text) if text.trim().is_empty() => None,
            Input::Submit(text) => {
                self.scroll_offset = 0;
                Some(Command::Submit(text))
            }
            Input::Edited | Input::Ignored => None,
        }
    }

    pub fn paste(&mut self, text: &str, now: Instant) {
        self.last_input = now;
        if !self.awaiting() {
            self.composer.insert(text);
        }
    }

    pub fn printable(&mut self, width: u16) -> Vec<Line<'static>> {
        let now_ms = self.now_ms(Instant::now());
        let ctx = Ctx::new(self.theme, width, now_ms, self.expanded);
        let fresh = &self.transcript.items[self.printed.min(self.transcript.items.len())..];
        if fresh.is_empty() {
            return Vec::new();
        }
        self.printed = self.transcript.items.len();
        let mut lines = Vec::new();
        if self.mode == ScreenMode::Inline && !self.banner_printed {
            self.banner_printed = true;
            let header = banner::welcome_lines(
                &self.meta,
                now_ms,
                width,
                u16::try_from(banner::ORB_HEIGHT).unwrap_or(7),
                self.theme,
            );
            if !header.is_empty() {
                lines.extend(header);
                lines.push(Line::default());
            }
        }
        let body = render::transcript_lines(fresh, ctx);
        if !body.is_empty() {
            lines.extend(body);
            lines.push(Line::default());
        }
        lines
    }

    fn composer_hint(&self) -> &'static str {
        if self.paste {
            PASTE_HINT
        } else if self.meta.replay.is_some() {
            REPLAY_HINT
        } else if self.transcript.items.is_empty() && !self.running {
            DEFAULT_HINT
        } else {
            ""
        }
    }

    fn prompt_content(
        &self,
        inner: u16,
        caret: bool,
    ) -> (Vec<Line<'static>>, Option<usize>, Option<Line<'static>>) {
        if let (Some(live), Some(form)) = (
            approval::pending(self.transcript.live.as_ref()),
            &self.approval,
        ) {
            return (
                form.lines(live, inner, self.theme),
                None,
                Some(layout::titled_rule(
                    "permission",
                    inner.saturating_add(COMPOSER_INSET),
                    self.theme,
                )),
            );
        }
        let (rows, cursor) = self.composer.prompt_lines(
            inner,
            self.theme,
            self.focused,
            caret,
            self.composer_hint(),
        );
        (rows, cursor, None)
    }

    fn desired_inline_height(&self, size: Size, now: Instant) -> u16 {
        let inner = size.width.saturating_sub(COMPOSER_INSET).max(1);
        let (prompt_rows, _, _) = self.prompt_content(inner, self.caret_visible(now));
        let prompt_h = u16::try_from(prompt_rows.len())
            .unwrap_or(MAX_PROMPT_ROWS)
            .clamp(1, MAX_PROMPT_ROWS);
        let live_active = self.running || self.transcript.live.is_some();
        let tail_rows = if let Some(live) = &self.transcript.live {
            let ctx = Ctx::new(self.theme, size.width, self.now_ms(now), self.expanded);
            u16::try_from(render::live_item(live, ctx).len())
                .unwrap_or(u16::MAX)
                .min(layout::inline_height(size.height))
        } else if self.transcript.items.is_empty() && self.printed == 0 {
            u16::try_from(
                banner::welcome_lines(
                    &self.meta,
                    self.now_ms(now),
                    size.width,
                    banner::ORB_HEIGHT as u16,
                    self.theme,
                )
                .len(),
            )
            .unwrap_or(0)
        } else {
            0
        };
        let chrome = 3 + u16::from(live_active) + u16::from(tail_rows > 0);
        tail_rows
            .saturating_add(prompt_h)
            .saturating_add(chrome)
            .clamp(layout::MIN_VIEWPORT, size.height)
    }

    pub fn build_screen(&mut self, area: Rect, now: Instant) -> Screen {
        let width = area.width.max(1);
        let now_ms = self.now_ms(now);
        let caret = self.caret_visible(now);
        let inner = width.saturating_sub(COMPOSER_INSET).max(1);
        let (prompt, prompt_cursor, approval_rule) = self.prompt_content(inner, caret);
        let prompt_len = capped_prompt_rows(prompt.len(), prompt_cursor.is_some());
        let live = render::working(
            &self.transcript,
            self.running,
            self.elapsed_run_ms(now),
            width,
            now_ms,
            self.theme,
        );
        let view = layout::viewport_layout(area, prompt_len, live.is_some());
        let tail_height = usize::from(view.tail.height);
        self.last_tail_height = tail_height;

        let ctx = Ctx::new(self.theme, width, now_ms, self.expanded);
        let (tail, tail_from_top) = match self.mode {
            ScreenMode::Fullscreen => {
                let banner_max =
                    if self.transcript.items.is_empty() && self.transcript.live.is_none() {
                        view.tail.height
                    } else {
                        u16::try_from(banner::ORB_HEIGHT).unwrap_or(7)
                    };
                let mut combined =
                    banner::welcome_lines(&self.meta, now_ms, width, banner_max, self.theme);
                let banner_rows = combined.len();
                let mut body = render::transcript_lines(&self.transcript.items, ctx);
                if let Some(live_card) = &self.transcript.live {
                    let live_lines = render::live_item(live_card, ctx);
                    if !live_lines.is_empty() {
                        if !body.is_empty() {
                            body.push(Line::default());
                        }
                        body.extend(live_lines);
                    }
                }
                let body_empty = body.is_empty();
                if !combined.is_empty() && !body_empty {
                    combined.push(Line::default());
                }
                combined.extend(body);
                let total = combined.len();
                self.last_total_rows = total;
                let max_scroll = total.saturating_sub(tail_height);
                if self.scroll_offset > max_scroll {
                    self.scroll_offset = max_scroll;
                }
                if body_empty {
                    self.banner_visible = banner_rows > 0 && tail_height > 0;
                    combined.truncate(tail_height);
                    (combined, true)
                } else {
                    let end = total.saturating_sub(self.scroll_offset);
                    let start = end.saturating_sub(tail_height);
                    self.banner_visible = banner_rows > 0 && start < banner_rows;
                    (combined[start..end].to_vec(), false)
                }
            }
            ScreenMode::Inline => {
                self.scroll_offset = 0;
                if let Some(live_card) = &self.transcript.live {
                    self.banner_visible = false;
                    let lines = render::live_item(live_card, ctx);
                    self.last_total_rows = lines.len();
                    (lines, false)
                } else if self.transcript.items.is_empty() && self.printed == 0 {
                    let lines = banner::welcome_lines(
                        &self.meta,
                        now_ms,
                        width,
                        view.tail.height,
                        self.theme,
                    );
                    self.banner_visible = !lines.is_empty();
                    self.last_total_rows = lines.len();
                    (lines, true)
                } else {
                    self.banner_visible = false;
                    self.last_total_rows = 0;
                    (Vec::new(), false)
                }
            }
        };

        let rule = if let Some(rule) = approval_rule {
            Some(rule)
        } else if self.scroll_offset > 0 {
            Some(layout::latest_rule(self.scroll_offset, width, self.theme))
        } else if self.paste {
            Some(layout::titled_rule("paste", width, self.theme))
        } else if self.composer.text().starts_with('!') {
            Some(layout::titled_rule("shell", width, self.theme))
        } else {
            Some(layout::rule_line(width, self.theme))
        };

        let notice = self.notice.as_ref().and_then(|notice| {
            let room = width.saturating_sub(6);
            layout::border_notice(&notice.text, notice.error, room, self.theme)
        });

        let popup = if self.awaiting() {
            Vec::new()
        } else {
            self.composer.popup_lines(width, self.theme)
        };

        let status = layout::status_line(
            &StatusInput {
                model: (!self.meta.model.is_empty()).then_some(self.meta.model.as_str()),
                workspace: (!self.meta.workspace.is_empty())
                    .then_some(self.meta.workspace.as_str()),
                branch: self.meta.branch.as_deref(),
                permissions: (!self.meta.permissions.is_empty())
                    .then_some(self.meta.permissions.as_str()),
                replay: self.meta.replay.as_deref(),
                turn: self.transcript.turn,
                max_turns: self.transcript.limits.as_ref().map(|l| l.turns),
                requests: self.transcript.requests,
                max_requests: self.transcript.limits.as_ref().map(|l| l.requests),
                files: self.transcript.files.len(),
                awaiting: self.awaiting(),
                expanded: self.expanded,
                paste: self.paste,
            },
            width,
            self.theme,
        );

        Screen {
            tail,
            tail_from_top,
            popup,
            live,
            rule,
            notice,
            prompt,
            prompt_cursor,
            status,
        }
    }

    pub fn render(&mut self, frame: &mut Frame<'_>, now: Instant) {
        let screen = self.build_screen(frame.area(), now);
        render_screen(frame, &screen, self.theme);
    }
}

pub fn render_screen(frame: &mut Frame<'_>, screen: &Screen, theme: Theme) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if let Some(background) = theme.background() {
        frame
            .buffer_mut()
            .set_style(area, Style::default().bg(background));
    }
    let prompt_rows = capped_prompt_rows(screen.prompt.len(), screen.prompt_cursor.is_some());
    let view: Viewport = layout::viewport_layout(area, prompt_rows, screen.live.is_some());

    if view.tail.height > 0 {
        let rows = if screen.tail_from_top {
            head_rows(&screen.tail, view.tail.height)
        } else {
            tail_rows(&screen.tail, view.tail.height)
        };
        frame.render_widget(Paragraph::new(rows), view.tail);
    }

    if view.live.height > 0
        && let Some(live) = &screen.live
    {
        frame.render_widget(Paragraph::new(live.clone()), view.live);
    }

    if view.rule.height > 0 {
        let rule = screen
            .rule
            .clone()
            .unwrap_or_else(|| layout::rule_line(area.width, theme));
        frame.render_widget(Paragraph::new(rule), view.rule);
    }

    if view.prompt.height > 0 {
        let visible = match screen.prompt_cursor {
            Some(cursor_row) => window_rows(&screen.prompt, cursor_row, view.prompt.height),
            None => head_rows(&screen.prompt, view.prompt.height),
        };
        let rows: Vec<Line<'static>> = visible
            .iter()
            .map(|line| layout::composer_row(line, area.width, theme))
            .collect();
        frame.render_widget(Paragraph::new(rows), view.prompt);
    }

    if view.bottom.height > 0 && view.bottom.y > view.rule.y {
        let [_, _, _, corner] = theme.corners();
        render_border(
            frame,
            layout::composer_bottom(area.width, theme),
            screen.notice.as_ref(),
            corner,
            view.bottom,
            theme,
        );
    }

    if view.status.height > 0 {
        frame.render_widget(Paragraph::new(screen.status.clone()), view.status);
    }

    if let Some(rect) = popup_area(area, view.rule.y, screen.popup.len()) {
        frame.render_widget(Clear, rect);
        if let Some(background) = theme.background() {
            frame
                .buffer_mut()
                .set_style(rect, Style::default().bg(background));
        }
        frame.render_widget(Paragraph::new(screen.popup.clone()), rect);
    }
}

fn capped_prompt_rows(prompt_len: usize, has_cursor: bool) -> u16 {
    let rows = u16::try_from(prompt_len).unwrap_or(u16::MAX).max(1);
    if has_cursor {
        rows.min(MAX_PROMPT_ROWS)
    } else {
        rows
    }
}

fn render_border(
    frame: &mut Frame<'_>,
    border: Line<'static>,
    notice: Option<&Line<'static>>,
    corner: &'static str,
    area: Rect,
    theme: Theme,
) {
    let Some(notice) = notice else {
        frame.render_widget(Paragraph::new(border), area);
        return;
    };
    let mut notice = notice.clone();
    notice
        .spans
        .push(Span::styled(corner, theme.composer_border()));
    let width = u16::try_from(layout::measured(&notice)).unwrap_or(area.width);
    let x = area.right().saturating_sub(width).max(area.x);
    let left_w = x.saturating_sub(area.x);
    if left_w > 0 {
        frame.render_widget(Paragraph::new(border), Rect::new(area.x, area.y, left_w, 1));
    }
    frame.render_widget(
        Paragraph::new(notice),
        Rect::new(x, area.y, area.right().saturating_sub(x), 1),
    );
}

fn window_rows(lines: &[Line<'static>], cursor: usize, height: u16) -> Vec<Line<'static>> {
    let height = usize::from(height);
    if lines.len() <= height || height == 0 {
        return lines[..lines.len().min(height)].to_vec();
    }
    let cursor = cursor.min(lines.len() - 1);
    let end = (cursor + 1).max(height).min(lines.len());
    let start = end.saturating_sub(height);
    lines[start..end].to_vec()
}

fn tail_rows(lines: &[Line<'static>], height: u16) -> Vec<Line<'static>> {
    let height = usize::from(height);
    let start = lines.len().saturating_sub(height);
    lines[start..].to_vec()
}

fn head_rows(lines: &[Line<'static>], height: u16) -> Vec<Line<'static>> {
    lines.iter().take(usize::from(height)).cloned().collect()
}

fn popup_area(area: Rect, rule_y: u16, rows: usize) -> Option<Rect> {
    if rows == 0 {
        return None;
    }
    let height = u16::try_from(rows)
        .unwrap_or(1)
        .min(area.height.saturating_sub(2).max(1));
    let y = rule_y.saturating_sub(height).max(area.y);
    Some(Rect::new(area.x, y, area.width, height))
}

pub fn run(
    theme: Theme,
    mode: ScreenMode,
    updates: mpsc::Receiver<Update>,
    commands: mpsc::Sender<Command>,
) -> io::Result<()> {
    let mut app = App::with_mode(theme, mode);
    let mut session = Session::start(mode)?;
    let mut last_size = session.read_size()?;
    let now = Instant::now();
    let mut last_draw = now.checked_sub(DRAW_GAP).unwrap_or(now);
    let mut last_anim = now;
    let mut last_caret = app.caret_visible(now);
    let mut dirty = true;
    let mut immediate = true;
    let mut warmed = false;

    loop {
        let now = Instant::now();
        let mut updated = false;
        loop {
            match updates.try_recv() {
                Ok(update) => {
                    app.update_at(update, now);
                    updated = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    app.closed = true;
                    break;
                }
            }
        }
        if app.expire_notice(now) {
            dirty = true;
        }
        let size = session.read_size()?;
        if updated || size != last_size {
            dirty = true;
            last_size = size;
        }
        if updated && mode == ScreenMode::Inline {
            session.print(app.printable(size.width))?;
        }
        if app.closed() {
            break;
        }
        if app.take_redraw() {
            session.force_redraw()?;
            dirty = true;
            immediate = true;
        }

        let caret_now = app.caret_visible(now);
        if caret_now != last_caret {
            last_caret = caret_now;
            dirty = true;
        }
        if let Some(cadence) = app.animation_cadence()
            && now.saturating_duration_since(last_anim) >= cadence
        {
            last_anim = now;
            dirty = true;
        }

        if dirty && (immediate || now.saturating_duration_since(last_draw) >= DRAW_GAP) {
            let inline_h = if mode == ScreenMode::Inline {
                app.desired_inline_height(size, now)
            } else {
                size.height
            };
            session.begin_frame(size, inline_h)?;
            session.terminal().draw(|frame| {
                let screen = app.build_screen(frame.area(), now);
                render_screen(frame, &screen, theme);
            })?;
            session.end_frame()?;
            app.mark_drawn(now);
            last_draw = now;
            dirty = false;
            immediate = false;
            if !warmed {
                highlight::warm_async();
                warmed = true;
            }
        }

        let mut wait = CHANNEL_POLL;
        if dirty {
            wait = wait.min(DRAW_GAP.saturating_sub(now.saturating_duration_since(last_draw)));
        }
        if let Some(cadence) = app.animation_cadence() {
            wait = wait.min(cadence.saturating_sub(now.saturating_duration_since(last_anim)));
        }
        if let Some(until_blink) = app.time_until_blink(now) {
            wait = wait.min(until_blink);
        }
        if let Some(until_notice) = app.time_until_notice_expiry(now) {
            wait = wait.min(until_notice);
        }
        wait = wait.max(Duration::from_millis(1));

        if event::poll(wait)? {
            let mut should_exit = false;
            for _ in 0..16 {
                let now = Instant::now();
                let command = match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        dirty = true;
                        immediate = true;
                        app.handle_key(key, now)
                    }
                    Event::Paste(text) => {
                        dirty = true;
                        immediate = true;
                        app.paste(&text, now);
                        None
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                        immediate = true;
                        None
                    }
                    Event::FocusGained => {
                        app.set_focused(true, now);
                        dirty = true;
                        immediate = true;
                        None
                    }
                    Event::FocusLost => {
                        app.set_focused(false, now);
                        dirty = true;
                        immediate = true;
                        None
                    }
                    _ => None,
                };
                if let Some(command) = command {
                    let quit = command == Command::Exit;
                    if commands.send(command).is_err() || quit {
                        should_exit = true;
                        break;
                    }
                }
                if !event::poll(Duration::from_micros(200))? {
                    break;
                }
            }
            if should_exit {
                break;
            }
        }
    }

    session.finish()
}

#[cfg(test)]
mod tests {
    use super::{APPROVAL_GUARD, App, Command, NOTICE_TTL, RequestGuard, SessionMeta, Update};
    use crate::approval::Answer;
    use crate::theme::{ColorTier, GlyphTier, Theme};
    use jev_core::transcript::SessionEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn request_guard_anchors_to_first_draw_for_300ms() {
        let mut guard = RequestGuard::default();
        let t0 = Instant::now();
        guard.watch(Some("bash\ncargo test".to_owned()));
        assert!(guard.holds(t0));
        guard.drawn(t0);
        assert!(guard.holds(t0 + Duration::from_millis(100)));
        assert!(guard.holds(t0 + Duration::from_millis(250)));
        assert!(!guard.holds(t0 + Duration::from_millis(250) + APPROVAL_GUARD));
    }

    #[test]
    fn app_handles_ctrl_o_notice_expiry_and_guarded_approval() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let mut app = App::new(theme);
        let t0 = Instant::now();
        app.update_at(
            Update::Meta(SessionMeta {
                version: "0.4.0".to_owned(),
                model: "jev-v1".to_owned(),
                workspace: "/tmp/demo".to_owned(),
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
        assert!(!app.expire_notice(t0 + Duration::from_secs(1)));
        assert!(app.expire_notice(t0 + NOTICE_TTL));

        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL), t0),
            None
        );
        assert!(app.expanded());

        let args = json!({"command": "ls"}).as_object().cloned().expect("obj");
        app.update_at(
            Update::Session(SessionEvent::Permission {
                tool: "bash".into(),
                args,
            }),
            t0,
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), t0),
            None
        );
        app.mark_drawn(t0);
        assert_eq!(
            app.handle_key(
                KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
                t0 + APPROVAL_GUARD
            ),
            Some(Command::Answer(Answer::Allow))
        );
    }

    #[test]
    fn focus_loss_pauses_animation_and_hides_caret() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let mut app = App::new(theme);
        let t0 = Instant::now();
        assert!(app.animation_cadence().is_some());
        assert!(app.caret_visible(t0));
        app.set_focused(false, t0);
        assert_eq!(app.animation_cadence(), None);
        assert!(!app.caret_visible(t0));
    }
}
