use crate::highlight::Highlighter;
use crate::layout::{clean, wrap};
use crate::theme::{Glyph, Role, Theme};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

struct Writer {
    theme: Theme,
    width: usize,
    out: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    prefix: Vec<Span<'static>>,
    modifiers: Modifier,
    role: Option<Role>,
    lists: Vec<Option<u64>>,
    quote: usize,
    code: Option<(Highlighter, String)>,
    link: Option<String>,
}

pub fn render(text: &str, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let mut writer = Writer {
        theme,
        width: width.max(8),
        out: Vec::new(),
        spans: Vec::new(),
        prefix: Vec::new(),
        modifiers: Modifier::empty(),
        role: None,
        lists: Vec::new(),
        quote: 0,
        code: None,
        link: None,
    };
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(&clean(text), options) {
        writer.event(event);
    }
    writer.flush();
    while writer.out.last().is_some_and(|line| line.width() == 0) {
        writer.out.pop();
    }
    writer.out
}

impl Writer {
    fn style(&self) -> Style {
        self.theme
            .style(self.role.unwrap_or(Role::Primary))
            .add_modifier(self.modifiers)
    }

    fn push(&mut self, text: &str) {
        let style = self.style();
        self.spans.push(Span::styled(text.to_owned(), style));
    }

    fn indent(&self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for _ in 0..self.quote {
            spans.push(Span::styled(
                format!("{} ", self.theme.glyph(Glyph::Bar)),
                self.theme.style(Role::Quote),
            ));
        }
        spans.push(Span::raw("  ".repeat(self.lists.len().saturating_sub(1))));
        spans
    }

    fn flush(&mut self) {
        if self.spans.is_empty() {
            return;
        }
        let lead = if self.prefix.is_empty() {
            self.indent()
        } else {
            std::mem::take(&mut self.prefix)
        };
        let lead_width: usize = lead.iter().map(Span::width).sum();
        let body = Line::from(std::mem::take(&mut self.spans));
        let continuation = self.indent();
        let pad: usize = continuation.iter().map(Span::width).sum();
        for (index, row) in wrap(body, self.width.saturating_sub(lead_width).max(4))
            .into_iter()
            .enumerate()
        {
            let mut spans = if index == 0 {
                lead.clone()
            } else {
                let mut spans = continuation.clone();
                spans.push(Span::raw(" ".repeat(lead_width.saturating_sub(pad))));
                spans
            };
            spans.extend(row.spans);
            self.out.push(Line::from(spans));
        }
    }

    fn blank(&mut self) {
        self.flush();
        if self.out.last().is_some_and(|line| line.width() > 0) {
            self.out.push(Line::default());
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => match &mut self.code {
                Some((_, buffer)) => buffer.push_str(&text),
                None => self.push(&text),
            },
            Event::Code(text) => {
                let style = self.theme.style(Role::Accent).add_modifier(self.modifiers);
                self.spans.push(Span::styled(text.into_string(), style));
            }
            Event::SoftBreak => self.push(" "),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.blank();
                let rule = self.theme.glyph(Glyph::Rule).repeat(self.width.min(40));
                self.out
                    .push(Line::styled(rule, self.theme.style(Role::Border)));
                self.out.push(Line::default());
            }
            Event::TaskListMarker(done) => self.push(if done { "[x] " } else { "[ ] " }),
            Event::Html(raw) | Event::InlineHtml(raw) => self.push(&raw),
            Event::InlineMath(text) | Event::DisplayMath(text) => self.push(&text),
            Event::FootnoteReference(label) => self.push(&format!("[{label}]")),
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.blank();
                self.role = Some(Role::Heading);
                if level != HeadingLevel::H1 {
                    let marks = "#".repeat(level as usize);
                    self.push(&format!("{marks} "));
                }
            }
            Tag::BlockQuote(_) => {
                self.blank();
                self.quote += 1;
                self.role = Some(Role::Quote);
            }
            Tag::CodeBlock(kind) => {
                self.blank();
                let token = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split([' ', ',', '{'])
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((Highlighter::new(&token, self.theme), String::new()));
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.blank();
                } else {
                    self.flush();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1);
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number += 1;
                        marker
                    }
                    _ => format!("{} ", self.theme.glyph(Glyph::Bullet)),
                };
                let mut prefix = self.indent();
                prefix.truncate(self.quote);
                prefix.push(Span::raw("  ".repeat(depth)));
                prefix.push(Span::styled(marker, self.theme.style(Role::Dim)));
                self.prefix = prefix;
            }
            Tag::Emphasis => self.modifiers.insert(Modifier::ITALIC),
            Tag::Strong => self.modifiers.insert(Modifier::BOLD),
            Tag::Strikethrough => self.modifiers.insert(Modifier::CROSSED_OUT),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.role = Some(Role::Link);
                self.link = Some(dest_url.into_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.lists.is_empty() {
                    self.out.push(Line::default());
                }
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.role = None;
                self.out.push(Line::default());
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.role = (self.quote > 0).then_some(Role::Quote);
                self.out.push(Line::default());
            }
            TagEnd::CodeBlock => {
                if let Some((mut highlighter, buffer)) = self.code.take() {
                    let bar = Span::styled(
                        format!("{} ", self.theme.glyph(Glyph::Bar)),
                        self.theme.style(Role::Border),
                    );
                    let body = buffer.strip_suffix('\n').unwrap_or(&buffer);
                    for text in body.split('\n') {
                        let mut spans = self.indent();
                        spans.push(bar.clone());
                        spans.extend(highlighter.line(text));
                        self.out.push(Line::from(spans));
                    }
                }
                self.out.push(Line::default());
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.out.push(Line::default());
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis => self.modifiers.remove(Modifier::ITALIC),
            TagEnd::Strong => self.modifiers.remove(Modifier::BOLD),
            TagEnd::Strikethrough => self.modifiers.remove(Modifier::CROSSED_OUT),
            TagEnd::Link | TagEnd::Image => {
                self.role = (self.quote > 0).then_some(Role::Quote);
                let shown: String = self
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                if let Some(url) = self.link.take()
                    && !shown.ends_with(url.as_str())
                {
                    let dim = self.theme.style(Role::Dim);
                    self.spans.push(Span::styled(format!(" ({url})"), dim));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ColorTier, GlyphTier};

    fn text(markdown: &str, width: usize) -> Vec<String> {
        let theme = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        render(markdown, theme, width)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn renders_blocks() {
        let out = text(
            "## Title\n\nSome **bold** and `code`.\n\n- one\n- two\n  1. nested\n\n```rust\nfn x() {}\n```\n\n> quoted",
            40,
        );
        assert_eq!(
            out,
            [
                "## Title",
                "",
                "Some bold and code.",
                "",
                "• one",
                "• two",
                "  1. nested",
                "",
                "│ fn x() {}",
                "",
                "│ quoted",
            ]
        );
    }

    #[test]
    fn wraps_list_items_under_their_text() {
        assert_eq!(
            text("- alpha beta gamma delta", 14),
            ["• alpha beta ", "  gamma delta"]
        );
        assert_eq!(text("[site](https://x.dev)", 40), ["site (https://x.dev)"]);
    }
}
