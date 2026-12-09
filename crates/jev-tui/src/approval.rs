use crate::layout::{clip_line, fit_key_hints, one_line, wrap_spans};
use crate::theme::{Role, Theme};
use jev_core::transcript::{Live, ToolStatus};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Always,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Moved,
    Answer(Answer),
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalForm {
    pub selected: usize,
    key: String,
}

impl ApprovalForm {
    pub fn new(live: &Live) -> Self {
        Self {
            selected: 0,
            key: key_for(live),
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn matches(&self, live: &Live) -> bool {
        self.key == key_for(live)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Action::Ignored;
        }
        match key.code {
            KeyCode::Up => {
                self.selected = (self.selected + 2) % 3;
                Action::Moved
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % 3;
                Action::Moved
            }
            KeyCode::Char('1') | KeyCode::Char('y' | 'Y') => {
                self.selected = 0;
                Action::Answer(Answer::Allow)
            }
            KeyCode::Char('2') | KeyCode::Char('a' | 'A') => {
                self.selected = 1;
                Action::Answer(Answer::Always)
            }
            KeyCode::Char('3') | KeyCode::Char('n' | 'N') => {
                self.selected = 2;
                Action::Answer(Answer::Deny)
            }
            KeyCode::Esc => Action::Answer(Answer::Deny),
            KeyCode::Enter => Action::Answer(match self.selected {
                0 => Answer::Allow,
                1 => Answer::Always,
                _ => Answer::Deny,
            }),
            _ => Action::Ignored,
        }
    }

    pub fn lines(&self, live: &Live, width: u16, theme: Theme) -> Vec<Line<'static>> {
        let width = width.max(1);
        let tool = one_line(&live.card.tool);
        let target = one_line(&live.card.target);
        let question = if target.is_empty() {
            format!("Allow {tool}?")
        } else {
            format!("Allow {tool} {target}?")
        };
        let mut lines = wrap_spans(
            &[
                Span::styled(
                    format!("{} ", theme.check()),
                    theme.style(Role::FormSelected),
                ),
                Span::styled(
                    question,
                    theme.style(Role::Primary).add_modifier(Modifier::BOLD),
                ),
            ],
            width,
        );
        lines.push(Line::default());
        let options = [
            "Allow once".to_owned(),
            format!("Always allow {tool}"),
            "Deny".to_owned(),
        ];
        for (index, label) in options.into_iter().enumerate() {
            let current = index == self.selected;
            let arrow = if current {
                format!("{} ", theme.arrow())
            } else {
                "  ".to_owned()
            };
            let ordinal_role = if current {
                Role::FormSelected
            } else {
                Role::FormOrdinal
            };
            let label_style = if current {
                theme.style(Role::FormSelected).add_modifier(Modifier::BOLD)
            } else {
                theme.style(Role::FormOption)
            };
            let row = Line::from(vec![
                Span::styled(arrow, theme.style(Role::FormSelected)),
                Span::styled(format!("{}. ", index + 1), theme.style(ordinal_role)),
                Span::styled(label, label_style),
            ]);
            lines.push(clip_line(row, width, theme));
        }
        lines.push(Line::default());
        lines.push(fit_key_hints(
            &[
                (format!("{}{}", theme.up(), theme.down()), "select"),
                ("1-3".to_owned(), "choose"),
                ("enter".to_owned(), "confirm"),
                ("esc".to_owned(), "deny"),
            ],
            width,
            theme,
        ));
        lines
    }
}

pub fn key_for(live: &Live) -> String {
    format!("{}\n{}", live.card.tool, live.card.target)
}

pub fn answer(key: KeyEvent) -> Option<Answer> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char('y' | 'Y' | '1') => Some(Answer::Allow),
        KeyCode::Char('a' | 'A' | '2') => Some(Answer::Always),
        KeyCode::Char('n' | 'N' | '3') | KeyCode::Esc => Some(Answer::Deny),
        _ => None,
    }
}

pub fn pending(live: Option<&Live>) -> Option<&Live> {
    live.filter(|live| live.card.status == ToolStatus::Awaiting)
}

#[cfg(test)]
mod tests {
    use super::{Action, Answer, ApprovalForm, answer};
    use crate::theme::{ColorTier, GlyphTier, Theme};
    use jev_core::transcript::{SessionEvent, Transcript};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    #[test]
    fn maps_hotkeys_and_form_navigation() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(answer(key(KeyCode::Char('y'))), Some(Answer::Allow));
        assert_eq!(answer(key(KeyCode::Char('a'))), Some(Answer::Always));
        assert_eq!(answer(key(KeyCode::Char('n'))), Some(Answer::Deny));
        assert_eq!(answer(key(KeyCode::Esc)), Some(Answer::Deny));
        assert_eq!(answer(key(KeyCode::Char('x'))), None);
        assert_eq!(
            answer(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            None
        );

        let mut transcript = Transcript::new();
        let args = json!({"command": "cargo test"})
            .as_object()
            .cloned()
            .expect("JSON object");
        transcript.apply_session(&SessionEvent::Permission {
            tool: "bash".into(),
            args,
        });
        let live = transcript.live.as_ref().expect("live");
        let mut form = ApprovalForm::new(live);
        assert_eq!(form.selected, 0);
        assert_eq!(form.handle_key(key(KeyCode::Down)), Action::Moved);
        assert_eq!(form.selected, 1);
        assert_eq!(
            form.handle_key(key(KeyCode::Enter)),
            Action::Answer(Answer::Always)
        );
        assert_eq!(form.handle_key(key(KeyCode::Up)), Action::Moved);
        assert_eq!(form.selected, 0);
        assert_eq!(form.handle_key(key(KeyCode::Up)), Action::Moved);
        assert_eq!(form.selected, 2);
        assert_eq!(
            form.handle_key(key(KeyCode::Enter)),
            Action::Answer(Answer::Deny)
        );
        assert_eq!(
            form.handle_key(key(KeyCode::Char('1'))),
            Action::Answer(Answer::Allow)
        );
        assert_eq!(
            form.handle_key(key(KeyCode::Char('2'))),
            Action::Answer(Answer::Always)
        );
        assert_eq!(
            form.handle_key(key(KeyCode::Char('3'))),
            Action::Answer(Answer::Deny)
        );

        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        form.selected = 0;
        let rows: Vec<String> = form
            .lines(live, 60, theme)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            rows,
            [
                "● Allow bash cargo test?",
                "",
                "› 1. Allow once",
                "  2. Always allow bash",
                "  3. Deny",
                "",
                "↑↓ select   1-3 choose   enter confirm   esc deny",
            ]
        );
    }
}
