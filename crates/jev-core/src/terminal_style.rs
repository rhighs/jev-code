use std::sync::LazyLock;

use regex::Regex;

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|#.*$|\b(?:def|return|if|else|elif|for|while|in|import|from|as|break|continue|pass|True|False|None|const|let|function|export|true|false|null)\b|\b\d+(?:\.\d+)?\b"#)
        .unwrap_or_else(|error| unreachable!("invalid token expression: {error}"))
});

pub fn is_interactive_tty(stdin: bool, out: bool) -> bool {
    stdin && out
}

pub fn terminal_color(tty: bool, no_color: Option<&str>, term: Option<&str>) -> bool {
    tty && no_color.is_none() && term != Some("dumb")
}

pub fn paint(text: &str, code: u8, enabled: bool) -> String {
    if enabled {
        format!("\u{1b}[{code}m{text}\u{1b}[0m")
    } else {
        text.to_owned()
    }
}

pub fn highlight_code(line: &str, enabled: bool) -> String {
    if !enabled {
        return line.to_owned();
    }
    TOKENS
        .replace_all(line, |captures: &regex::Captures<'_>| {
            let token = &captures[0];
            let code = match token.chars().next() {
                Some('#') => 2,
                Some('"' | '\'') => 32,
                Some('0'..='9') => 35,
                _ => 36,
            };
            paint(token, code, true)
        })
        .into_owned()
}

fn strip_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            skip_escape(&mut chars);
        } else if ch == '\u{9b}' {
            skip_csi(&mut chars);
        } else {
            out.push(ch);
        }
    }
    out
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for ch in chars.by_ref() {
        if ('@'..='~').contains(&ch) {
            break;
        }
    }
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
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

pub fn sanitise(input: &str) -> String {
    strip_escapes(input)
        .chars()
        .filter(|ch| *ch == '\n' || *ch == '\t' || !ch.is_control())
        .collect()
}

pub fn display_text(text: &str) -> String {
    let mut out = String::new();
    for ch in strip_escapes(text).chars() {
        match ch {
            '\n' => out.push(ch),
            '\t' => out.push_str("    "),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\u{0}'..='\u{1f}' => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            _ => out.push(ch),
        }
    }
    out
}

pub fn fit_line(text: &str, width: usize) -> String {
    let text = display_text(text).replace('\n', "↵");
    let mut result = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let size = if u32::from(ch) >= 0x1100 { 2 } else { 1 };
        if used + size > width.saturating_sub(1) {
            result.push('…');
            break;
        }
        result.push(ch);
        used += size;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_requires_a_tty_without_no_color_or_a_dumb_terminal() {
        assert!(is_interactive_tty(true, true));
        assert!(!is_interactive_tty(false, true));
        assert!(!is_interactive_tty(true, false));
        assert!(terminal_color(true, None, None));
        assert!(!terminal_color(false, None, None));
        assert!(!terminal_color(true, Some(""), Some("xterm")));
        assert!(!terminal_color(true, None, Some("dumb")));
        assert_eq!(paint("x", 32, false), "x");
        assert_eq!(paint("x", 32, true), "\u{1b}[32mx\u{1b}[0m");
    }

    #[test]
    fn highlights_keywords_strings_numbers_and_comments_without_nesting() {
        assert_eq!(highlight_code("x = 1", false), "x = 1");
        assert_eq!(
            highlight_code("return 'x' + 1 # def", true),
            format!(
                "{} {} + {} {}",
                paint("return", 36, true),
                paint("'x'", 32, true),
                paint("1", 35, true),
                paint("# def", 2, true)
            )
        );
        assert_eq!(highlight_code("different", true), "different");
    }

    #[test]
    fn removes_terminal_sequences_and_displays_other_controls_and_tabs() {
        assert_eq!(
            display_text("\u{1b}[31mred\u{1b}[0m\tx\r\n\u{0}\u{7}\u{8}\u{c}"),
            "red    x\\r\n\\u0000\\u0007\\b\\f"
        );
        assert_eq!(
            display_text("x\u{1b}]8;;http://a\u{1b}\\y\u{1b}]8;;\u{7}z"),
            "xyz"
        );
        assert_eq!(sanitise("a\u{1b}[31mb\u{1b}[0m\u{7}c\td"), "abc\td");
    }

    #[test]
    fn clips_by_conservative_width_and_marks_newlines() {
        assert_eq!(fit_line("abcdef", 5), "abcd…");
        assert_eq!(fit_line("a\nb", 8), "a↵b");
        assert_eq!(fit_line("界界", 4), "界…");
        assert_eq!(fit_line("", 0), "");
        assert_eq!(fit_line("x", 0), "…");
    }
}
