use crate::theme::{ColorTier, Theme};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use std::fmt;
use std::sync::LazyLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::FontStyle;
use syntect::parsing::{SyntaxReference, SyntaxSet};
use two_face::theme::{EmbeddedLazyThemeSet, EmbeddedThemeName};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEMES: LazyLock<EmbeddedLazyThemeSet> = LazyLock::new(two_face::theme::extra);

pub struct Highlighter {
    lines: Option<HighlightLines<'static>>,
    theme: Theme,
}

impl fmt::Debug for Highlighter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Highlighter")
            .field("active", &self.lines.is_some())
            .field("theme", &self.theme)
            .finish()
    }
}

impl Highlighter {
    pub fn new(token: &str, theme: Theme) -> Self {
        let colored = matches!(
            theme.color_tier(),
            ColorTier::TrueColor | ColorTier::Ansi256
        );
        let name = if theme.light() {
            EmbeddedThemeName::InspiredGithub
        } else {
            EmbeddedThemeName::Base16OceanDark
        };
        let lines = colored
            .then(|| syntax(token))
            .flatten()
            .map(|syntax| HighlightLines::new(syntax, THEMES.get(name)));
        Self { lines, theme }
    }

    pub fn for_path(path: &str, theme: Theme) -> Self {
        Self::new(&token_of(path), theme)
    }

    pub fn line(&mut self, text: &str) -> Vec<Span<'static>> {
        let theme = self.theme;
        let Some(lines) = &mut self.lines else {
            return vec![Span::raw(text.to_owned())];
        };
        let input = format!("{text}\n");
        match lines.highlight_line(&input, &SYNTAXES) {
            Ok(regions) => regions
                .into_iter()
                .filter_map(|(style, piece)| {
                    let piece = piece.trim_end_matches('\n');
                    (!piece.is_empty())
                        .then(|| Span::styled(piece.to_owned(), convert(theme, style)))
                })
                .collect(),
            Err(_) => vec![Span::raw(text.to_owned())],
        }
    }
}

fn syntax(token: &str) -> Option<&'static SyntaxReference> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    SYNTAXES
        .find_syntax_by_token(token)
        .or_else(|| SYNTAXES.find_syntax_by_extension(token))
}

pub fn token_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.')
        .map_or(name, |(_, extension)| extension)
        .to_ascii_lowercase()
}

fn convert(theme: Theme, style: syntect::highlighting::Style) -> Style {
    let color = style.foreground;
    let mut out = theme
        .rgb(color.r, color.g, color.b)
        .map_or_else(Style::default, |fg| Style::default().fg(fg));
    if style.font_style.contains(FontStyle::BOLD) {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::GlyphTier;

    #[test]
    fn highlights_known_languages_and_keeps_text() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let spans = Highlighter::new("rs", theme).line("fn main() {}");
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "fn main() {}");
        assert!(spans.len() > 1);
        assert!(spans.iter().any(|span| span.style.fg.is_some()));
    }

    #[test]
    fn plain_without_color_or_unknown_language() {
        let mono = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        assert_eq!(Highlighter::new("rs", mono).line("fn x").len(), 1);
        let color = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        assert_eq!(Highlighter::new("nolang", color).line("fn x").len(), 1);
        assert_eq!(token_of("src/Main.RS"), "rs");
        assert_eq!(token_of("Makefile"), "makefile");
    }
}
