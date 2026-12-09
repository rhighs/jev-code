use crate::layout::{clip_line, expand_tabs, sanitise};
use crate::theme::{ColorTier, Role, Theme};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::fmt;
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SyntectColor, FontStyle, Theme as SyntectTheme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use two_face::theme::{EmbeddedThemeName, extra};

struct Assets {
    syntaxes: SyntaxSet,
    dark: SyntectTheme,
    light: SyntectTheme,
}

static ASSETS: OnceLock<Assets> = OnceLock::new();

fn assets() -> &'static Assets {
    ASSETS.get_or_init(|| {
        let themes = extra();
        Assets {
            syntaxes: two_face::syntax::extra_newlines(),
            dark: themes.get(EmbeddedThemeName::Base16OceanDark).clone(),
            light: themes.get(EmbeddedThemeName::InspiredGithub).clone(),
        }
    })
}

pub(crate) fn warm_async() {
    if ASSETS.get().is_some() {
        return;
    }
    static WARMED: OnceLock<()> = OnceLock::new();
    WARMED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("jev-highlight-warm".into())
            .spawn(|| {
                let _ = assets();
            });
    });
}

pub(crate) struct Highlighter {
    lines: Option<HighlightLines<'static>>,
    plain_fg: Option<SyntectColor>,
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
    pub(crate) fn new(token: &str, theme: Theme) -> Self {
        let colored = theme.color_tier() != ColorTier::Mono;
        let (lines, plain_fg) = if colored {
            let assets = assets();
            let palette = if theme.light() {
                &assets.light
            } else {
                &assets.dark
            };
            let plain_fg = palette.settings.foreground;
            let lines = syntax(&assets.syntaxes, token).map(|s| HighlightLines::new(s, palette));
            (lines, plain_fg)
        } else {
            (None, None)
        };
        Self {
            lines,
            plain_fg,
            theme,
        }
    }

    pub(crate) fn for_path(path: &str, theme: Theme) -> Self {
        Self::new(&token_of(path), theme)
    }

    pub(crate) fn line(&mut self, text: &str) -> Vec<Span<'static>> {
        let theme = self.theme;
        let plain_fg = self.plain_fg;
        let Some(lines) = &mut self.lines else {
            return vec![Span::styled(text.to_owned(), theme.style(Role::Code))];
        };
        let input = format!("{text}\n");
        let assets = assets();
        match lines.highlight_line(&input, &assets.syntaxes) {
            Ok(regions) => regions
                .into_iter()
                .filter_map(|(style, piece)| {
                    let piece = piece.trim_end_matches(['\n', '\r']);
                    (!piece.is_empty())
                        .then(|| Span::styled(piece.to_owned(), convert(theme, style, plain_fg)))
                })
                .collect(),
            Err(_) => vec![Span::styled(text.to_owned(), theme.style(Role::Code))],
        }
    }

    pub(crate) fn block(&mut self, code: &str, width: u16) -> Vec<Line<'static>> {
        let clean = expand_tabs(&sanitise(code));
        clean
            .split('\n')
            .map(|line| clip_line(Line::from(self.line(line)), width, self.theme))
            .collect()
    }
}

fn syntax<'a>(syntaxes: &'a SyntaxSet, token: &str) -> Option<&'a SyntaxReference> {
    let token = token.split_whitespace().next().unwrap_or_default().trim();
    if token.is_empty() {
        return None;
    }
    syntaxes
        .find_syntax_by_token(token)
        .or_else(|| syntaxes.find_syntax_by_extension(token))
}

fn token_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.')
        .map_or(name, |(_, extension)| extension)
        .to_ascii_lowercase()
}

fn convert(
    theme: Theme,
    style: syntect::highlighting::Style,
    plain_fg: Option<SyntectColor>,
) -> Style {
    let mut out = if plain_fg == Some(style.foreground) {
        theme.style(Role::Code)
    } else {
        let color = style.foreground;
        theme
            .rgb(color.r, color.g, color.b)
            .map_or_else(Style::default, |fg| Style::default().fg(fg))
    };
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
