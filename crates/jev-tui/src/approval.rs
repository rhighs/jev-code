use crate::layout::one_line;
use crate::theme::{Glyph, Role, Theme};
use jev_core::transcript::{Live, ToolStatus};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Deny,
    Always,
}

pub fn answer(key: KeyEvent) -> Option<Answer> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => Some(Answer::Allow),
        KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(Answer::Deny),
        KeyCode::Char('a' | 'A') => Some(Answer::Always),
        _ => None,
    }
}

pub fn pending(live: Option<&Live>) -> Option<&Live> {
    live.filter(|live| live.card.status == ToolStatus::Awaiting)
}

pub fn overlay(live: &Live, theme: Theme, width: usize, drafting: bool) -> Vec<Line<'static>> {
    let ellipsis = theme.glyph(Glyph::Ellipsis);
    let rule = theme.glyph(Glyph::Rule).repeat(width);
    let target = one_line(&live.card.target);
    let question = if target.is_empty() {
        format!("Allow {}?", live.card.tool)
    } else {
        format!("Allow {} {target}?", live.card.tool)
    };
    let sep = theme.glyph(Glyph::Separator);
    let keys = if drafting {
        format!("send or erase your line, then y allow {sep} n deny {sep} a always")
    } else {
        format!("y allow {sep} n deny {sep} a always")
    };
    vec![
        Line::styled(rule, theme.style(Role::Border)),
        crate::layout::clip_line(
            Line::from(vec![
                Span::styled(
                    format!("{} ", theme.glyph(Glyph::Awaiting)),
                    theme.style(Role::Warning),
                ),
                Span::styled(question, theme.style(Role::Strong)),
            ]),
            width,
            ellipsis,
        ),
        crate::layout::clip_line(
            Line::styled(format!("  {keys}"), theme.style(Role::Dim)),
            width,
            ellipsis,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_keys_to_answers() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(answer(key(KeyCode::Char('y'))), Some(Answer::Allow));
        assert_eq!(answer(key(KeyCode::Esc)), Some(Answer::Deny));
        assert_eq!(answer(key(KeyCode::Char('a'))), Some(Answer::Always));
        assert_eq!(answer(key(KeyCode::Char('x'))), None);
        assert_eq!(
            answer(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            None
        );
    }
}
