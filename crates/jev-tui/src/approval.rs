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
pub(crate) enum Action {
    Moved,
    Answer(Answer),
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalForm {
    selected: usize,
    key: String,
}

impl ApprovalForm {
    pub(crate) fn new(live: &Live) -> Self {
        Self {
            selected: 0,
            key: key_for(live),
        }
    }

    pub(crate) fn matches(&self, live: &Live) -> bool {
        self.key == key_for(live)
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Action {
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

    pub(crate) fn lines(&self, live: &Live, width: u16, theme: Theme) -> Vec<Line<'static>> {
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

pub(crate) fn key_for(live: &Live) -> String {
    format!("{}\n{}", live.card.tool, live.card.target)
}

pub(crate) fn pending(live: Option<&Live>) -> Option<&Live> {
    live.filter(|live| live.card.status == ToolStatus::Awaiting)
}
