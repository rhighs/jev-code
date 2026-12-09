use crate::layout::{clip_line, fit_end, measure, one_line, sanitise, wrap_spans_cursor};
use crate::theme::{Role, Theme};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

pub const POPUP_ROWS: usize = 6;

pub const COMMANDS: [&str; 12] = [
    "/help",
    "/status",
    "/plan",
    "/history",
    "/files",
    "/show",
    "/trace",
    "/clear",
    "/cancel",
    "/permissions",
    "/paste",
    "/exit",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

pub const COMMAND_SPECS: [CommandSpec; 12] = [
    CommandSpec {
        name: "help",
        args: "",
        description: "Show commands and shortcuts",
    },
    CommandSpec {
        name: "status",
        args: "",
        description: "Show current activity and last run",
    },
    CommandSpec {
        name: "plan",
        args: "",
        description: "Show the latest plan",
    },
    CommandSpec {
        name: "history",
        args: "",
        description: "Show recent tasks and outcomes",
    },
    CommandSpec {
        name: "files",
        args: "",
        description: "List written or edited files",
    },
    CommandSpec {
        name: "show",
        args: "<path>",
        description: "View a file with line numbers",
    },
    CommandSpec {
        name: "trace",
        args: "[n]",
        description: "List recent decisions and alternatives",
    },
    CommandSpec {
        name: "clear",
        args: "",
        description: "Start a fresh conversation",
    },
    CommandSpec {
        name: "cancel",
        args: "",
        description: "Cancel the current run",
    },
    CommandSpec {
        name: "permissions",
        args: "ask|auto",
        description: "Configure shell approval policy",
    },
    CommandSpec {
        name: "paste",
        args: "",
        description: "Enter multiline paste mode",
    },
    CommandSpec {
        name: "exit",
        args: "",
        description: "Cancel current work and exit",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupItem {
    pub name: &'static str,
    pub label: String,
    pub args: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Popup {
    pub start: usize,
    pub end: usize,
    pub query: String,
    pub items: Vec<PopupItem>,
    pub selected: usize,
}

impl Popup {
    pub fn selected_item(&self) -> Option<&PopupItem> {
        self.items.get(self.selected)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Edited,
    Submit(String),
    Ignored,
}

#[derive(Debug, Clone, Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    history: Vec<String>,
    recall: Option<usize>,
    draft: String,
    popup_selected: usize,
    popup_query: String,
    popup_dismissed: bool,
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.set(String::new());
        self.recall = None;
    }

    fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
        self.reset_popup_state();
    }

    fn reset_popup_state(&mut self) {
        self.popup_dismissed = false;
        self.sync_popup_selection();
    }

    fn sync_popup_selection(&mut self) {
        let Some((_, _, query)) = self.slash_trigger() else {
            self.popup_selected = 0;
            self.popup_query.clear();
            return;
        };
        if query != self.popup_query {
            self.popup_query = query;
            self.popup_selected = 0;
        }
    }

    pub fn insert(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.reset_popup_state();
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |ch| self.cursor + ch.len_utf8())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at)
    }

    fn word_start(&self) -> usize {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end_matches([' ', '\n']);
        trimmed.rfind([' ', '\n']).map_or(0, |at| at + 1)
    }

    fn vertical(&mut self, up: bool) -> bool {
        let start = self.line_start();
        let column = self.text[start..self.cursor].chars().count();
        let (from, to) = if up {
            if start == 0 {
                return false;
            }
            let end = start - 1;
            (self.text[..end].rfind('\n').map_or(0, |at| at + 1), end)
        } else {
            let end = self.line_end();
            if end == self.text.len() {
                return false;
            }
            let from = end + 1;
            (
                from,
                self.text[from..]
                    .find('\n')
                    .map_or(self.text.len(), |at| from + at),
            )
        };
        self.cursor = self.text[from..to]
            .char_indices()
            .nth(column)
            .map_or(to, |(index, _)| from + index);
        self.sync_popup_selection();
        true
    }

    fn recall(&mut self, up: bool) {
        let Some(last) = self.history.len().checked_sub(1) else {
            return;
        };
        let index = match (self.recall, up) {
            (None, true) => {
                self.draft = self.text.clone();
                Some(last)
            }
            (None, false) => return,
            (Some(index), true) => Some(index.saturating_sub(1)),
            (Some(index), false) if index < last => Some(index + 1),
            (Some(_), false) => None,
        };
        self.recall = index;
        let text = index.map_or_else(|| self.draft.clone(), |index| self.history[index].clone());
        self.set(text);
    }

    fn slash_trigger(&self) -> Option<(usize, usize, String)> {
        if self.text.is_empty() || self.text.starts_with('!') {
            return None;
        }
        let before = &self.text[..self.cursor];
        let token_start = before
            .char_indices()
            .rfind(|(_, ch)| ch.is_whitespace())
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        if token_start >= self.cursor {
            return None;
        }
        let token = &self.text[token_start..self.cursor];
        let query = token.strip_prefix('/')?;
        if query.starts_with('/') {
            return None;
        }
        Some((token_start, self.cursor, query.to_owned()))
    }

    pub fn popup(&self) -> Option<Popup> {
        if self.popup_dismissed {
            return None;
        }
        let (start, end, query) = self.slash_trigger()?;
        let items = slash_items(&query);
        if items.is_empty() {
            return None;
        }
        let selected = self.popup_selected.min(items.len().saturating_sub(1));
        Some(Popup {
            start,
            end,
            query,
            items,
            selected,
        })
    }

    fn move_popup(&mut self, delta: isize) -> bool {
        let Some(popup) = self.popup() else {
            return false;
        };
        let count = popup.items.len() as isize;
        self.popup_selected = (popup.selected as isize + delta).rem_euclid(count) as usize;
        true
    }

    fn accept_popup(&mut self, trailing_space: bool) -> bool {
        let Some(popup) = self.popup() else {
            return false;
        };
        let Some(item) = popup.selected_item() else {
            return false;
        };
        let after = &self.text[popup.end..];
        let extra = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(after.len(), |(idx, _)| idx);
        let replace_end = popup.end + extra;
        let replacement = if trailing_space && !item.args.is_empty() {
            format!("/{} ", item.name)
        } else {
            format!("/{}", item.name)
        };
        self.text
            .replace_range(popup.start..replace_end, &replacement);
        self.cursor = popup.start + replacement.len();
        self.popup_selected = 0;
        self.popup_query.clear();
        self.popup_dismissed = true;
        true
    }

    fn complete_for_submit(&mut self) {
        let Some(popup) = self.popup() else {
            return;
        };
        let leading_only = self.text[..popup.start].chars().all(char::is_whitespace);
        let at_token_end = self.text[popup.end..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
        if leading_only && at_token_end {
            self.accept_popup(false);
        }
    }

    fn submit(&mut self) -> Input {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.recall = None;
        self.popup_selected = 0;
        self.popup_query.clear();
        self.popup_dismissed = false;
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        Input::Submit(text)
    }

    fn remove(&mut self, from: usize, to: usize) -> Input {
        if from == to {
            return Input::Ignored;
        }
        self.text.replace_range(from..to, "");
        self.cursor = from;
        self.reset_popup_state();
        Input::Edited
    }

    pub fn key(&mut self, key: KeyEvent) -> Input {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.popup().is_some() {
            match key.code {
                KeyCode::Up if !ctrl && !alt => {
                    self.move_popup(-1);
                    return Input::Edited;
                }
                KeyCode::Down if !ctrl && !alt => {
                    self.move_popup(1);
                    return Input::Edited;
                }
                KeyCode::Tab if !ctrl && !alt => {
                    if self.accept_popup(true) {
                        return Input::Edited;
                    }
                }
                KeyCode::Esc => {
                    self.popup_dismissed = true;
                    return Input::Edited;
                }
                KeyCode::Enter if !shift && !alt && !ctrl => {
                    self.complete_for_submit();
                    return self.submit();
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Enter if shift || alt => self.newline(),
            KeyCode::Char('j') if ctrl => self.newline(),
            KeyCode::Enter => {
                if self.text[..self.cursor].ends_with('\\') {
                    let at = self.previous();
                    self.text.replace_range(at..self.cursor, "\n");
                    self.reset_popup_state();
                    return Input::Edited;
                }
                self.submit()
            }
            KeyCode::Char('a') if ctrl => self.jump(self.line_start()),
            KeyCode::Char('e') if ctrl => self.jump(self.line_end()),
            KeyCode::Char('b') if ctrl => self.jump(self.previous()),
            KeyCode::Char('f') if ctrl => self.jump(self.next()),
            KeyCode::Char('u') if ctrl => self.remove(self.line_start(), self.cursor),
            KeyCode::Char('k') if ctrl => self.remove(self.cursor, self.line_end()),
            KeyCode::Char('w') if ctrl => self.remove(self.word_start(), self.cursor),
            KeyCode::Backspace if alt || ctrl => self.remove(self.word_start(), self.cursor),
            KeyCode::Char(ch) if !ctrl => {
                self.insert(ch.encode_utf8(&mut [0; 4]));
                Input::Edited
            }
            KeyCode::Backspace => self.remove(self.previous(), self.cursor),
            KeyCode::Delete => self.remove(self.cursor, self.next()),
            KeyCode::Left => self.jump(self.previous()),
            KeyCode::Right => self.jump(self.next()),
            KeyCode::Home => self.jump(self.line_start()),
            KeyCode::End => self.jump(self.line_end()),
            KeyCode::Up | KeyCode::Down => {
                let up = key.code == KeyCode::Up;
                if !self.vertical(up) {
                    self.recall(up);
                }
                Input::Edited
            }
            KeyCode::Tab => {
                self.popup_dismissed = false;
                if self.accept_popup(true) {
                    Input::Edited
                } else {
                    Input::Ignored
                }
            }
            _ => Input::Ignored,
        }
    }

    fn newline(&mut self) -> Input {
        self.insert("\n");
        Input::Edited
    }

    fn jump(&mut self, to: usize) -> Input {
        self.cursor = to;
        self.sync_popup_selection();
        Input::Edited
    }

    pub fn prompt_lines(
        &self,
        width: u16,
        theme: Theme,
        focused: bool,
        caret: bool,
        hint: &str,
    ) -> (Vec<Line<'static>>, Option<usize>) {
        let marker = format!("{} ", theme.arrow());
        let marker_width = u16::try_from(measure(&marker)).unwrap_or(2);
        let available = width.saturating_sub(marker_width).max(1);

        if self.text.is_empty() {
            let mut spans = vec![
                Span::styled(
                    marker,
                    theme
                        .style(Role::ComposerMarker)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    match (focused, caret) {
                        (true, true) => theme.cursor().to_owned(),
                        (true, false) => " ".to_owned(),
                        (false, _) => String::new(),
                    },
                    theme.style(Role::ComposerText).add_modifier(Modifier::BOLD),
                ),
            ];
            if !hint.is_empty() {
                let placeholder = fit_end(
                    hint,
                    usize::from(available.saturating_sub(1)),
                    theme.overflow(),
                );
                if !placeholder.is_empty() {
                    spans.push(Span::styled(placeholder, theme.style(Role::Faint)));
                }
            }
            return (
                vec![clip_line(Line::from(spans), width, theme)],
                focused.then_some(0),
            );
        }

        let chars: Vec<char> = self.text.chars().collect();
        let cursor = if focused {
            self.text[..self.cursor].chars().count().min(chars.len())
        } else {
            usize::MAX
        };
        let cmds = command_ranges(&chars);
        let mut rows = Vec::new();
        let mut line_start = 0usize;
        let mut cursor_row = None;
        while line_start <= chars.len() {
            let line_end = chars[line_start..]
                .iter()
                .position(|value| *value == '\n')
                .map_or(chars.len(), |index| line_start + index);
            let (spans, cursor_span) = line_spans(
                &chars[line_start..line_end],
                line_start,
                (cursor, caret),
                &cmds,
                theme,
            );
            let (mut wrapped, row_in_line) = wrap_spans_cursor(&spans, available, cursor_span);
            if wrapped.is_empty() {
                wrapped.push(Line::default());
            }
            if let Some(local) = row_in_line {
                cursor_row = Some(rows.len() + local);
            }
            rows.extend(wrapped);
            if line_end >= chars.len() {
                break;
            }
            line_start = line_end + 1;
        }
        for (index, row) in rows.iter_mut().enumerate() {
            let prefix = if index == 0 {
                marker.clone()
            } else {
                "  ".to_owned()
            };
            let mut spans = vec![Span::styled(
                prefix,
                theme
                    .style(Role::ComposerMarker)
                    .add_modifier(Modifier::BOLD),
            )];
            spans.append(&mut row.spans);
            *row = Line::from(spans);
        }
        (rows, cursor_row)
    }

    pub fn popup_lines(&self, width: u16, theme: Theme) -> Vec<Line<'static>> {
        let Some(popup) = self.popup() else {
            return Vec::new();
        };
        render_popup(&popup, width, POPUP_ROWS, theme)
    }
}

pub fn render_popup(
    popup: &Popup,
    width: u16,
    max_rows: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    let limit = max_rows.min(POPUP_ROWS);
    if limit == 0 || width == 0 || popup.items.is_empty() {
        return Vec::new();
    }
    let window = popup_window(popup.items.len(), popup.selected, limit);
    popup.items[window.clone()]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let index = window.start + offset;
            let selected = index == popup.selected;
            let mark = if selected {
                format!("{} ", theme.arrow())
            } else {
                "  ".to_owned()
            };
            let mut spans = vec![Span::styled(
                mark,
                theme.style(if selected {
                    Role::FormSelected
                } else {
                    Role::Faint
                }),
            )];
            spans.push(Span::styled(
                one_line(&item.label),
                theme
                    .style(if selected {
                        Role::FormSelected
                    } else {
                        Role::Primary
                    })
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            if !item.args.is_empty() {
                spans.push(Span::styled(
                    format!(" {}", item.args),
                    theme.style(Role::Dim),
                ));
            }
            if !item.description.is_empty() {
                spans.push(Span::styled(
                    format!("  {}", theme.chrome_text(item.description)),
                    theme.style(Role::Faint),
                ));
            }
            clip_line(Line::from(spans), width, theme)
        })
        .collect()
}

fn popup_window(total: usize, selected: usize, height: usize) -> std::ops::Range<usize> {
    let height = height.max(1).min(total);
    let end = (selected + 1).max(height).min(total);
    let start = end.saturating_sub(height);
    start..end
}

fn slash_items(query: &str) -> Vec<PopupItem> {
    let needle = query.to_ascii_lowercase();
    let mut prefix = Vec::new();
    let mut contains = Vec::new();
    for spec in COMMAND_SPECS {
        let name = spec.name;
        let item = || PopupItem {
            name,
            label: format!("/{name}"),
            args: spec.args,
            description: spec.description,
        };
        if needle.is_empty() || name.starts_with(&needle) {
            prefix.push(item());
        } else if name.contains(&needle) || is_subsequence(&needle, name) {
            contains.push(item());
        }
    }
    prefix.extend(contains);
    prefix
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle
        .chars()
        .all(|target| chars.any(|candidate| candidate == target))
}

fn known_command(name: &str) -> bool {
    COMMAND_SPECS.iter().any(|spec| spec.name == name) || matches!(name, "end" | "abort")
}

fn command_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    if chars.first() == Some(&'!') {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || chars[i - 1].is_whitespace();
        if boundary && chars[i] == '/' {
            let end = chars[i..]
                .iter()
                .position(|value| value.is_whitespace())
                .map_or(chars.len(), |n| i + n);
            let name: String = chars[i + 1..end].iter().collect();
            if !name.starts_with('/') && known_command(&name) {
                out.push((i, end));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn line_spans(
    line: &[char],
    offset: usize,
    (cursor, caret): (usize, bool),
    cmds: &[(usize, usize)],
    theme: Theme,
) -> (Vec<Span<'static>>, Option<usize>) {
    let text: String = line.iter().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cursor_span: Option<usize> = None;
    let push_span = |spans: &mut Vec<Span<'static>>,
                     cursor_span: &mut Option<usize>,
                     chunk: String,
                     style: Style,
                     is_cursor: bool| {
        if is_cursor {
            *cursor_span = Some(spans.len());
            spans.push(Span::styled(chunk, style));
            return;
        }
        let last_idx = spans.len().checked_sub(1);
        if last_idx.is_some()
            && *cursor_span != last_idx
            && let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(&chunk);
            return;
        }
        spans.push(Span::styled(chunk, style));
    };
    let mut index = 0usize;
    let mut column = 0usize;
    for grapheme in text.graphemes(true) {
        let start = offset + index;
        let end = start + grapheme.chars().count();
        let under_cursor = cursor >= start && cursor < end;
        let in_cmd = cmds.iter().any(|&(from, to)| start >= from && start < to);
        let role = if in_cmd {
            Role::ComposerCommand
        } else {
            Role::ComposerText
        };
        let mut style = theme.style(role);
        if grapheme == "\t" {
            let stop = 4 - column % 4;
            column += stop;
            if under_cursor && caret {
                push_span(
                    &mut spans,
                    &mut cursor_span,
                    " ".to_owned(),
                    style
                        .add_modifier(Modifier::REVERSED)
                        .add_modifier(Modifier::BOLD),
                    true,
                );
                if stop > 1 {
                    push_span(
                        &mut spans,
                        &mut cursor_span,
                        " ".repeat(stop - 1),
                        style,
                        false,
                    );
                }
            } else {
                push_span(
                    &mut spans,
                    &mut cursor_span,
                    " ".repeat(stop),
                    style,
                    under_cursor,
                );
            }
        } else {
            let clean = sanitise(grapheme);
            if !clean.is_empty() {
                column += measure(&clean);
                if under_cursor && caret {
                    style = style
                        .add_modifier(Modifier::REVERSED)
                        .add_modifier(Modifier::BOLD);
                }
                push_span(&mut spans, &mut cursor_span, clean, style, under_cursor);
            }
        }
        index = end - offset;
    }
    let line_end = offset + line.len();
    if cursor == line_end {
        cursor_span = Some(spans.len());
        spans.push(Span::styled(
            if caret { theme.cursor() } else { " " }.to_owned(),
            theme.style(Role::ComposerText).add_modifier(Modifier::BOLD),
        ));
    }
    (spans, cursor_span)
}

#[cfg(test)]
mod tests {
    use super::{Composer, Input, POPUP_ROWS};
    use crate::theme::{ColorTier, GlyphTier, Role, Theme};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Modifier;

    fn press(composer: &mut Composer, code: KeyCode, modifiers: KeyModifiers) -> Input {
        composer.key(KeyEvent::new(code, modifiers))
    }

    fn typed(composer: &mut Composer, text: &str) {
        for ch in text.chars() {
            press(composer, KeyCode::Char(ch), KeyModifiers::NONE);
        }
    }

    #[test]
    fn edits_and_submits_with_history() {
        let mut composer = Composer::new();
        typed(&mut composer, "x1 3");
        press(&mut composer, KeyCode::Left, KeyModifiers::NONE);
        typed(&mut composer, "2");
        assert_eq!(
            press(&mut composer, KeyCode::Enter, KeyModifiers::NONE),
            Input::Submit("x1 23".into())
        );
        typed(&mut composer, "draft");
        press(&mut composer, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(composer.text(), "x1 23");
        press(&mut composer, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(composer.text(), "draft");
        press(&mut composer, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert!(composer.is_empty());
    }

    #[test]
    fn multiline_input_moves_between_lines() {
        let mut composer = Composer::new();
        typed(&mut composer, "ab");
        press(&mut composer, KeyCode::Enter, KeyModifiers::SHIFT);
        typed(&mut composer, "cd\\");
        press(&mut composer, KeyCode::Enter, KeyModifiers::NONE);
        typed(&mut composer, "e");
        assert_eq!(composer.text(), "ab\ncd\ne");
        press(&mut composer, KeyCode::Up, KeyModifiers::NONE);
        press(&mut composer, KeyCode::Up, KeyModifiers::NONE);
        typed(&mut composer, "X");
        assert_eq!(composer.text(), "aXb\ncd\ne");
    }

    #[test]
    fn slash_popup_navigates_accepts_submits_and_dismisses() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let mut composer = Composer::new();
        typed(&mut composer, "/");
        let rows = composer.popup_lines(60, theme);
        assert_eq!(rows.len(), POPUP_ROWS);

        press(&mut composer, KeyCode::Down, KeyModifiers::NONE);
        press(&mut composer, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(composer.text(), "/status");
        assert!(composer.popup().is_none());

        composer.clear();
        typed(&mut composer, "/sh");
        press(&mut composer, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(composer.text(), "/show ");

        composer.clear();
        typed(&mut composer, "/he");
        assert_eq!(
            press(&mut composer, KeyCode::Enter, KeyModifiers::NONE),
            Input::Submit("/help".into())
        );

        typed(&mut composer, "/pl");
        assert!(composer.popup().is_some());
        press(&mut composer, KeyCode::Esc, KeyModifiers::NONE);
        assert!(composer.popup().is_none());
    }

    #[test]
    fn prompt_renders_non_bold_text_inline_blue_command_and_caret_before_placeholder() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let mut composer = Composer::new();
        let (empty, cursor) = composer.prompt_lines(40, theme, true, true, "describe a task");
        assert_eq!(cursor, Some(0));
        assert_eq!(empty[0].to_string(), "› █describe a task");

        typed(&mut composer, "/show src/lib.rs");
        let (rows, _) = composer.prompt_lines(40, theme, true, true, "");
        assert!(rows[0].spans.iter().any(|s| {
            s.content == "/show"
                && s.style.fg == theme.fg(Role::ComposerCommand)
                && !s.style.add_modifier.contains(Modifier::BOLD)
        }));
        assert!(rows[0].spans.iter().any(|s| {
            s.content == " src/lib.rs" && !s.style.add_modifier.contains(Modifier::BOLD)
        }));
    }
}
