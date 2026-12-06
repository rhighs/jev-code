use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

const TAB_WIDTH: usize = 4;

pub fn sanitise(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' | '\t' => out.push(ch),
            '\u{1b}' => skip_escape(&mut chars),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        }
        Some(']' | 'P' | '_' | '^') => {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '\u{7}' {
                    break;
                }
                if ch == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

pub fn one_line(input: &str) -> String {
    sanitise(input)
        .replace('\t', " ")
        .split('\n')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn expand_tabs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut column = 0;
    for ch in input.chars() {
        match ch {
            '\t' => {
                let pad = TAB_WIDTH - column % TAB_WIDTH;
                out.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            '\n' => {
                out.push(ch);
                column = 0;
            }
            c => {
                out.push(c);
                column += c.width().unwrap_or(0);
            }
        }
    }
    out
}

pub fn clean(input: &str) -> String {
    expand_tabs(&sanitise(input))
}

pub fn width(line: &Line<'_>) -> usize {
    line.spans.iter().map(|span| span.content.width()).sum()
}

pub fn clip(text: &str, max: usize, ellipsis: &str) -> String {
    if text.width() <= max {
        return text.to_owned();
    }
    let budget = max.saturating_sub(ellipsis.width());
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let cells = ch.width().unwrap_or(0);
        if used + cells > budget {
            break;
        }
        out.push(ch);
        used += cells;
    }
    if max >= ellipsis.width() {
        out.push_str(ellipsis);
    }
    out
}

pub fn clip_line(line: Line<'static>, max: usize, ellipsis: &str) -> Line<'static> {
    if width(&line) <= max {
        return line;
    }
    let budget = max.saturating_sub(ellipsis.width());
    let mut spans = Vec::new();
    let mut used = 0;
    let mut last = Style::default();
    for span in line.spans {
        last = span.style;
        let room = budget.saturating_sub(used);
        if room == 0 {
            break;
        }
        let text = clip(&span.content, room, "");
        used += text.width();
        let full = text.len() == span.content.len();
        spans.push(Span::styled(text, span.style));
        if !full {
            break;
        }
    }
    spans.push(Span::styled(ellipsis.to_owned(), last));
    Line::from(spans).style(line.style)
}

pub fn wrap(line: Line<'static>, max: usize) -> Vec<Line<'static>> {
    let max = max.max(1);
    if width(&line) <= max {
        return vec![line];
    }
    let style = line.style;
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0;
    for span in line.spans {
        for word in split_words(&span.content) {
            let cells = word.width();
            if used + cells > max && used > 0 {
                rows.push(Vec::new());
                used = 0;
                if word.trim().is_empty() {
                    continue;
                }
            }
            if cells > max {
                for ch in word.chars() {
                    let cells = ch.width().unwrap_or(0);
                    if used + cells > max {
                        rows.push(Vec::new());
                        used = 0;
                    }
                    push(&mut rows, ch.to_string(), span.style);
                    used += cells;
                }
                continue;
            }
            push(&mut rows, word.to_owned(), span.style);
            used += cells;
        }
    }
    rows.into_iter()
        .map(|spans| Line::from(spans).style(style))
        .collect()
}

pub fn wrap_all(lines: Vec<Line<'static>>, max: usize) -> Vec<Line<'static>> {
    lines.into_iter().flat_map(|line| wrap(line, max)).collect()
}

fn push(rows: &mut [Vec<Span<'static>>], text: String, style: Style) {
    let Some(row) = rows.last_mut() else {
        return;
    };
    match row.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(&text),
        _ => row.push(Span::styled(text, style)),
    }
}

fn split_words(text: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut in_space = None;
    for (index, ch) in text.char_indices() {
        let space = ch == ' ';
        if in_space.is_some_and(|previous| previous != space) {
            words.push(&text[start..index]);
            start = index;
        }
        in_space = Some(space);
    }
    if start < text.len() {
        words.push(&text[start..]);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitise_drops_escapes_and_controls() {
        assert_eq!(sanitise("a\u{1b}[31mb\u{1b}[0m\u{7}c\td"), "abc\td");
        assert_eq!(sanitise("x\u{1b}]8;;http://a\u{1b}\\y"), "xy");
        assert_eq!(one_line("  a\n\n b\t c "), "a b  c");
    }

    #[test]
    fn expand_tabs_aligns_to_tab_stops() {
        assert_eq!(expand_tabs("a\tb\n\tc"), "a   b\n    c");
    }

    #[test]
    fn clip_respects_wide_characters() {
        assert_eq!(clip("hello world", 8, "…"), "hello w…");
        assert_eq!(clip("日本語テキスト", 7, "…"), "日本語…");
        assert_eq!(clip("short", 8, "…"), "short");
    }

    #[test]
    fn wrap_breaks_on_word_boundaries() {
        let rows = wrap(Line::from("alpha beta gamma delta"), 11);
        let text: Vec<String> = rows.iter().map(ToString::to_string).collect();
        assert_eq!(text, ["alpha beta ", "gamma delta"]);
        let long = wrap(Line::from("abcdefghij"), 4);
        assert_eq!(long.len(), 3);
    }
}
