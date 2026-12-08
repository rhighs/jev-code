use crate::theme::{Glyph, Role, Theme};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

pub const COMMANDS: [&str; 12] = [
    "/help",
    "/status",
    "/plan",
    "/history",
    "/files",
    "/show",
    "/clear",
    "/cancel",
    "/permissions",
    "/paste",
    "/exit",
    "/trace",
];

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub lines: Vec<Line<'static>>,
    pub cursor: (u16, u16),
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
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
    }

    pub fn insert(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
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

    fn complete(&mut self) -> bool {
        if !self.text.starts_with('/') || self.text.contains(char::is_whitespace) {
            return false;
        }
        let hits: Vec<&str> = COMMANDS
            .iter()
            .copied()
            .filter(|command| command.starts_with(self.text.as_str()))
            .collect();
        match hits.as_slice() {
            [] => false,
            [only] => {
                self.set(format!("{only} "));
                true
            }
            [first, rest @ ..] => {
                let mut prefix = (*first).to_owned();
                for word in rest {
                    while !word.starts_with(prefix.as_str()) {
                        prefix.pop();
                    }
                }
                self.set(prefix);
                true
            }
        }
    }

    fn submit(&mut self) -> Input {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.recall = None;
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
        Input::Edited
    }

    pub fn key(&mut self, key: KeyEvent) -> Input {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Enter if shift || alt => self.newline(),
            KeyCode::Char('j') if ctrl => self.newline(),
            KeyCode::Enter => {
                if self.text[..self.cursor].ends_with('\\') {
                    let at = self.previous();
                    self.text.replace_range(at..self.cursor, "\n");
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
            KeyCode::Tab if self.complete() => Input::Edited,
            _ => Input::Ignored,
        }
    }

    fn newline(&mut self) -> Input {
        self.insert("\n");
        Input::Edited
    }

    fn jump(&mut self, to: usize) -> Input {
        self.cursor = to;
        Input::Edited
    }

    pub fn view(&self, theme: Theme, width: u16, label: Span<'static>, hint: &str) -> View {
        let gutter = label.width();
        let room = usize::from(width).saturating_sub(gutter).max(1);
        let mut rows: Vec<String> = vec![String::new()];
        let mut column = 0;
        let mut cursor = None;
        for (index, ch) in self.text.char_indices() {
            if index == self.cursor {
                cursor = Some((column, rows.len() - 1));
            }
            if ch == '\n' {
                rows.push(String::new());
                column = 0;
                continue;
            }
            let ch = if ch == '\t' || ch.is_control() {
                ' '
            } else {
                ch
            };
            let cells = ch.width().unwrap_or(0);
            if column + cells > room {
                rows.push(String::new());
                column = 0;
            }
            if let Some(row) = rows.last_mut() {
                row.push(ch);
            }
            column += cells;
        }
        let (mut x, mut y) = cursor.unwrap_or((column, rows.len() - 1));
        if x >= room {
            rows.push(String::new());
            (x, y) = (0, rows.len() - 1);
        }
        let pad = " ".repeat(gutter);
        let text = theme.style(Role::Prompt);
        let lines = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let lead = if index == 0 {
                    label.clone()
                } else {
                    Span::raw(pad.clone())
                };
                if self.text.is_empty() {
                    return Line::from(vec![
                        lead,
                        Span::styled(hint.to_owned(), theme.style(Role::Dim)),
                    ]);
                }
                Line::from(vec![lead, Span::styled(row, text)])
            })
            .collect();
        View {
            lines,
            cursor: (
                u16::try_from(x + gutter).unwrap_or(u16::MAX),
                u16::try_from(y).unwrap_or(u16::MAX),
            ),
        }
    }
}

pub fn label(theme: Theme, running: Option<usize>) -> Span<'static> {
    match running {
        Some(frame) => Span::styled(
            format!("{} {} ", theme.spinner(frame), theme.glyph(Glyph::Prompt)),
            theme.style(Role::Accent),
        ),
        None => Span::styled(
            format!("{} ", theme.glyph(Glyph::Prompt)),
            theme.style(Role::Prompt),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorTier, GlyphTier};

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
    fn tab_completes_slash_commands() {
        let mut composer = Composer::new();
        typed(&mut composer, "/he");
        press(&mut composer, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(composer.text(), "/help ");
        composer.clear();
        typed(&mut composer, "/p");
        press(&mut composer, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(composer.text(), "/p");
        typed(&mut composer, "e");
        press(&mut composer, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(composer.text(), "/permissions ");
    }

    #[test]
    fn view_wraps_and_places_the_cursor() {
        let theme = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        let mut composer = Composer::new();
        composer.insert("abcdefgh\nxy");
        let view = composer.view(theme, 6, label(theme, None), "");
        let text: Vec<String> = view.lines.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["› abcd", "  efgh", "  xy"]);
        assert_eq!(view.cursor, (4, 2));
        composer.clear();
        let empty = composer.view(theme, 30, label(theme, None), "type a task");
        assert_eq!(empty.lines[0].to_string(), "› type a task");
        assert_eq!(empty.cursor, (2, 0));
    }
}
