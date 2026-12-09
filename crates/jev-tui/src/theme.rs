use ratatui::style::{Color, Modifier, Style};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorTier {
    TrueColor,
    Ansi256,
    Ansi16,
    Mono,
}

impl ColorTier {
    pub fn detect(get: &impl Fn(&str) -> Option<String>) -> Self {
        if let Some(value) = get("JEV_COLOR")
            && let Some(tier) = Self::parse(&value)
        {
            return tier;
        }
        if get("NO_COLOR").is_some_and(|value| !value.is_empty()) {
            return Self::Mono;
        }
        let term = get("TERM").unwrap_or_default();
        if term.trim().eq_ignore_ascii_case("dumb") {
            return Self::Mono;
        }
        if let Some(colorterm) = get("COLORTERM") {
            let colorterm = colorterm.to_ascii_lowercase();
            if colorterm.contains("truecolor") || colorterm.contains("24bit") {
                return Self::TrueColor;
            }
        }
        if get("WT_SESSION").is_some_and(|value| !value.trim().is_empty()) {
            return Self::TrueColor;
        }
        if let Some(program) = get("TERM_PROGRAM") {
            let program = program.trim().to_ascii_lowercase();
            if matches!(
                program.as_str(),
                "iterm.app" | "ghostty" | "wezterm" | "vscode" | "hyper" | "warp" | "rio"
            ) {
                return Self::TrueColor;
            }
        }
        let term = term.trim().to_ascii_lowercase();
        if term.contains("truecolor")
            || term.contains("24bit")
            || term.ends_with("-direct")
            || matches!(
                term.as_str(),
                "xterm-ghostty"
                    | "xterm-kitty"
                    | "alacritty"
                    | "foot"
                    | "foot-extra"
                    | "wezterm"
                    | "rio"
                    | "contour"
                    | "mintty"
            )
        {
            return Self::TrueColor;
        }
        if term.contains("256color") || term.contains("256") {
            return Self::Ansi256;
        }
        Self::Ansi16
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "truecolor" | "24bit" | "rgb" => Some(Self::TrueColor),
            "256" | "ansi256" => Some(Self::Ansi256),
            "16" | "ansi" | "ansi16" => Some(Self::Ansi16),
            "mono" | "none" | "off" => Some(Self::Mono),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphTier {
    Blocks,
    Ascii,
}

impl GlyphTier {
    pub fn detect(get: &impl Fn(&str) -> Option<String>) -> Self {
        match get("JEV_GLYPHS").unwrap_or_default().as_str() {
            "ascii" => return Self::Ascii,
            "blocks" => return Self::Blocks,
            _ => {}
        }
        let term = get("TERM").unwrap_or_default();
        let dec = term
            .strip_prefix("vt")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if term == "dumb" || term == "linux" || dec {
            return Self::Ascii;
        }
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .filter_map(get)
            .find(|value| !value.is_empty());
        match locale {
            Some(locale) if !utf8(&locale) => Self::Ascii,
            _ => Self::Blocks,
        }
    }
}

fn utf8(locale: &str) -> bool {
    let locale = locale.to_ascii_lowercase();
    locale.contains("utf-8") || locale.contains("utf8")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Primary,
    ProseStrong,
    Link,
    Dim,
    Faint,
    Prompt,
    Running,
    Waiting,
    Done,
    Failed,
    Code,
    InlineCode,
    Warning,
    Error,
    ComposerMarker,
    ComposerText,
    ComposerBorder,
    ComposerCommand,
    ModeOn,
    FormText,
    FormOption,
    FormOrdinal,
    FormSelected,
    DiffAdded,
    DiffRemoved,
    DiffAddedEmphasis,
    DiffRemovedEmphasis,
    DiffHunk,
    Info,
    FeedbackWarning,
    FeedbackError,
    Attention,
    Selected,
    CommandPrompt,
    PlasmaPurple,
    PlasmaGreen,
    PlasmaOrange,
    PlasmaCore,
}

impl Role {
    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Primary
            | Self::ComposerMarker
            | Self::ComposerText
            | Self::FormText
            | Self::FormOption => (0xe8, 0xea, 0xef),
            Self::ProseStrong => (0xa6, 0xd8, 0xe8),
            Self::Link => (0x82, 0x9b, 0xff),
            Self::Prompt => (0xff, 0x94, 0x36),
            Self::Dim => (0x8f, 0x95, 0xa3),
            Self::Faint => (0x6d, 0x74, 0x82),
            Self::Running => (0xf0, 0xa8, 0x42),
            Self::Waiting | Self::FormSelected | Self::Selected | Self::ComposerCommand => {
                (0x7a, 0xa7, 0xff)
            }
            Self::Done | Self::ModeOn | Self::DiffAdded => (0x5f, 0xd7, 0x9a),
            Self::Failed | Self::Error | Self::DiffRemoved => (0xf2, 0x6d, 0x6d),
            Self::Code => (0xd4, 0xd8, 0xe2),
            Self::InlineCode => (0x26, 0x8b, 0x99),
            Self::Warning | Self::FeedbackWarning => (0xe5, 0xc0, 0x7b),
            Self::ComposerBorder | Self::FormOrdinal => (0x8b, 0x90, 0x9c),
            Self::DiffAddedEmphasis => (0x9b, 0xe8, 0xbb),
            Self::DiffRemovedEmphasis => (0xf6, 0x9a, 0x97),
            Self::DiffHunk => (0x7a, 0x8f, 0xb8),
            Self::CommandPrompt => (0x5f, 0xd7, 0xd8),
            Self::PlasmaPurple => (0xb4, 0x4c, 0xff),
            Self::PlasmaGreen => (0x22, 0xf2, 0xa2),
            Self::PlasmaOrange => (0xff, 0x7a, 0x24),
            Self::PlasmaCore => (0xff, 0xf0, 0xc2),
            Self::Info => (0xa6, 0xad, 0xbb),
            Self::FeedbackError => (0xef, 0x6f, 0x6b),
            Self::Attention => (0x5f, 0xc8, 0xd8),
        }
    }

    pub fn light_rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Dim | Self::ComposerBorder | Self::FormOrdinal => (0x5f, 0x66, 0x72),
            Self::Faint => (0x6d, 0x74, 0x82),
            Self::ProseStrong => (0x26, 0x5d, 0x72),
            Self::Link => (0x43, 0x38, 0xca),
            Self::Running => (0xa3, 0x5c, 0x00),
            Self::Waiting | Self::FormSelected | Self::Selected | Self::ComposerCommand => {
                (0x2f, 0x62, 0xc9)
            }
            Self::Done | Self::DiffAdded | Self::ModeOn => (0x1a, 0x7f, 0x4b),
            Self::Failed | Self::Error | Self::DiffRemoved | Self::FeedbackError => {
                (0xc0, 0x36, 0x2f)
            }
            Self::Warning | Self::FeedbackWarning => (0x8a, 0x61, 0x00),
            Self::Prompt => (0xa6, 0x44, 0x00),
            Self::Attention | Self::CommandPrompt => (0x00, 0x78, 0x8a),
            Self::Info => (0x5b, 0x62, 0x70),
            Self::PlasmaPurple => (0x6b, 0x21, 0xa8),
            Self::PlasmaGreen => (0x04, 0x78, 0x57),
            Self::PlasmaOrange => (0xc2, 0x41, 0x0c),
            Self::PlasmaCore => (0x92, 0x40, 0x0e),
            Self::DiffHunk => (0x3d, 0x5a, 0x99),
            Self::DiffAddedEmphasis => (0x0d, 0x5c, 0x33),
            Self::DiffRemovedEmphasis => (0x8f, 0x1f, 0x1a),
            Self::InlineCode => (0x0d, 0x6e, 0x7d),
            other => other.rgb(),
        }
    }

    pub fn ansi16(self) -> Color {
        match self {
            Self::Primary
            | Self::Code
            | Self::ComposerMarker
            | Self::ComposerText
            | Self::FormText
            | Self::FormOption => Color::Reset,
            Self::InlineCode | Self::CommandPrompt | Self::DiffHunk => Color::Cyan,
            Self::ProseStrong | Self::Attention => Color::LightCyan,
            Self::Link
            | Self::Waiting
            | Self::FormSelected
            | Self::Selected
            | Self::ComposerCommand => Color::LightBlue,
            Self::Dim | Self::Faint | Self::ComposerBorder | Self::Info | Self::FormOrdinal => {
                Color::Gray
            }
            Self::Prompt
            | Self::Error
            | Self::FeedbackError
            | Self::Failed
            | Self::DiffRemovedEmphasis
            | Self::PlasmaOrange => Color::LightRed,
            Self::Warning | Self::FeedbackWarning | Self::PlasmaCore => Color::LightYellow,
            Self::Running => Color::Yellow,
            Self::Done | Self::ModeOn | Self::DiffAddedEmphasis | Self::PlasmaGreen => {
                Color::LightGreen
            }
            Self::DiffAdded => Color::Green,
            Self::DiffRemoved => Color::Red,
            Self::PlasmaPurple => Color::LightMagenta,
        }
    }
}

pub fn hyperlinks(get: &impl Fn(&str) -> Option<String>) -> bool {
    match get("JEV_HYPERLINKS").as_deref().map(str::trim) {
        Some("on" | "1") => return true,
        Some("off" | "0") => return false,
        _ => {}
    }
    let term = get("TERM").unwrap_or_default();
    let term_lower = term.trim().to_ascii_lowercase();
    let multiplexed = get("TMUX").is_some_and(|value| !value.is_empty())
        || get("STY").is_some_and(|value| !value.is_empty())
        || get("ZELLIJ").is_some_and(|value| !value.is_empty())
        || get("ZELLIJ_SESSION_NAME").is_some_and(|value| !value.is_empty())
        || get("MOSH_CONNECTION").is_some_and(|value| !value.is_empty())
        || term_lower.starts_with("screen")
        || term_lower.starts_with("tmux");
    let dec_vt = term_lower
        .strip_prefix("vt")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let unsupported = matches!(
        term_lower.as_str(),
        "dumb" | "linux" | "vt" | "rxvt" | "urxvt"
    ) || dec_vt
        || term_lower.starts_with("rxvt-")
        || term_lower.starts_with("urxvt-");
    !(multiplexed || unsupported || get("TERM_PROGRAM").as_deref() == Some("Apple_Terminal"))
}

pub fn light_background(get: &impl Fn(&str) -> Option<String>) -> bool {
    if let Some(value) = get("JEV_THEME") {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("light") {
            return true;
        }
        if trimmed.eq_ignore_ascii_case("dark") {
            return false;
        }
    }
    if let Some(value) = get("JEV_BACKGROUND") {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("light") {
            return true;
        }
        if trimmed.eq_ignore_ascii_case("dark") {
            return false;
        }
    }
    get("COLORFGBG")
        .and_then(|value| value.rsplit(';').next()?.trim().parse::<u8>().ok())
        .is_some_and(|background| background == 7 || background == 15)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Theme {
    color: ColorTier,
    glyph: GlyphTier,
    links: bool,
    light: bool,
    opaque: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            color: ColorTier::TrueColor,
            glyph: GlyphTier::Blocks,
            links: false,
            light: false,
            opaque: false,
        }
    }
}

impl Theme {
    pub fn new(color: ColorTier, glyph: GlyphTier) -> Self {
        Self {
            color,
            glyph,
            links: false,
            light: false,
            opaque: false,
        }
    }

    pub fn detect(get: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            color: ColorTier::detect(&get),
            glyph: GlyphTier::detect(&get),
            links: hyperlinks(&get),
            light: light_background(&get),
            opaque: get("JEV_THEME_BACKGROUND")
                .as_deref()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("opaque")),
        }
    }

    pub fn with_links(self, links: bool) -> Self {
        Self { links, ..self }
    }

    pub fn with_light(self, light: bool) -> Self {
        Self { light, ..self }
    }

    pub fn with_opaque(self, opaque: bool) -> Self {
        Self { opaque, ..self }
    }

    pub fn with_color_tier(self, color: ColorTier) -> Self {
        Self { color, ..self }
    }

    pub fn links(self) -> bool {
        self.links
    }

    pub fn light(self) -> bool {
        self.light
    }

    pub fn opaque(self) -> bool {
        self.opaque
    }

    pub fn color_tier(self) -> ColorTier {
        self.color
    }

    pub fn glyph_tier(self) -> GlyphTier {
        self.glyph
    }

    pub fn composer_border(self) -> Style {
        self.style(Role::ComposerBorder)
    }

    pub fn background(self) -> Option<Color> {
        if !self.opaque {
            return None;
        }
        let (r, g, b) = if self.light {
            (255, 255, 255)
        } else {
            (30, 30, 30)
        };
        match self.color {
            ColorTier::Mono => None,
            ColorTier::TrueColor => Some(Color::Rgb(r, g, b)),
            ColorTier::Ansi256 => Some(Color::Indexed(nearest_256(r, g, b))),
            ColorTier::Ansi16 => Some(if self.light {
                Color::White
            } else {
                Color::Black
            }),
        }
    }

    pub fn fg(self, role: Role) -> Option<Color> {
        let (red, green, blue) = if self.light {
            role.light_rgb()
        } else {
            role.rgb()
        };
        match self.color {
            ColorTier::Mono => None,
            _ if matches!(
                role,
                Role::Primary
                    | Role::Code
                    | Role::ComposerMarker
                    | Role::ComposerText
                    | Role::FormText
                    | Role::FormOption
            ) =>
            {
                Some(if self.background().is_some() {
                    if self.light {
                        Color::Black
                    } else {
                        Color::White
                    }
                } else {
                    Color::Reset
                })
            }
            ColorTier::TrueColor => Some(Color::Rgb(red, green, blue)),
            ColorTier::Ansi256 => Some(Color::Indexed(nearest_256(red, green, blue))),
            ColorTier::Ansi16 if self.light => Some(on_light(role.ansi16())),
            ColorTier::Ansi16 => Some(role.ansi16()),
        }
    }

    pub fn style(self, role: Role) -> Style {
        let style = match self.fg(role) {
            Some(color) => Style::default().fg(color),
            None => Style::default(),
        };
        match role {
            Role::DiffAddedEmphasis | Role::DiffRemovedEmphasis => {
                style.add_modifier(Modifier::REVERSED)
            }
            Role::Link => style.add_modifier(Modifier::UNDERLINED),
            Role::Selected
            | Role::ComposerCommand
            | Role::CommandPrompt
            | Role::ModeOn
            | Role::FeedbackError
            | Role::FeedbackWarning
            | Role::Warning
            | Role::Error
            | Role::Failed
            | Role::Waiting
                if self.color == ColorTier::Mono =>
            {
                style.add_modifier(Modifier::BOLD)
            }
            Role::InlineCode => match self.code_background() {
                Some(color) => style.bg(color),
                None => style,
            },
            Role::Faint | Role::Dim | Role::ComposerBorder if self.color == ColorTier::Mono => {
                style.add_modifier(Modifier::DIM)
            }
            _ => style,
        }
    }

    fn code_background(self) -> Option<Color> {
        if !self.opaque {
            return None;
        }
        let (red, green, blue) = if self.light {
            (0xe8, 0xea, 0xee)
        } else {
            (0x2c, 0x30, 0x38)
        };
        match self.color {
            ColorTier::Mono => None,
            ColorTier::TrueColor => Some(Color::Rgb(red, green, blue)),
            ColorTier::Ansi256 => Some(Color::Indexed(nearest_256(red, green, blue))),
            ColorTier::Ansi16 if self.light => Some(Color::Gray),
            ColorTier::Ansi16 => Some(Color::DarkGray),
        }
    }

    pub fn rgb(self, red: u8, green: u8, blue: u8) -> Option<Color> {
        match self.color {
            ColorTier::TrueColor => Some(Color::Rgb(red, green, blue)),
            ColorTier::Ansi256 => Some(Color::Indexed(nearest_256(red, green, blue))),
            ColorTier::Ansi16 => Some(nearest_16(red, green, blue)),
            ColorTier::Mono => None,
        }
    }

    pub fn user_style(self) -> Style {
        self.style(Role::Prompt).add_modifier(Modifier::BOLD)
    }

    pub fn check(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "●",
            GlyphTier::Ascii => "*",
        }
    }

    pub fn cross(self) -> &'static str {
        match (self.glyph, self.color) {
            (GlyphTier::Blocks, ColorTier::Mono) => "×",
            (GlyphTier::Blocks, _) => "●",
            (GlyphTier::Ascii, _) => "x",
        }
    }

    pub fn user_mark(self) -> &'static str {
        self.arrow()
    }

    pub fn bullet(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "•",
            GlyphTier::Ascii => "-",
        }
    }

    pub fn arrow(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "›",
            GlyphTier::Ascii => ">",
        }
    }

    pub fn cursor(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "█",
            GlyphTier::Ascii => "_",
        }
    }

    pub fn dotted(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "◌",
            GlyphTier::Ascii => "o",
        }
    }

    pub fn pending_circle(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "○",
            GlyphTier::Ascii => "o",
        }
    }

    pub fn spinner(self, now_ms: f64) -> &'static str {
        const PULSE: [&str; 6] = ["●", "◉", "◎", "○", "◎", "◉"];
        const ASCII: [&str; 6] = ["*", "O", "o", ".", "o", "O"];
        let ms = if now_ms.is_finite() {
            now_ms.max(0.0)
        } else {
            0.0
        };
        let frame = (ms / 160.0) as usize;
        match self.glyph {
            GlyphTier::Blocks => PULSE[frame % PULSE.len()],
            GlyphTier::Ascii => ASCII[frame % ASCII.len()],
        }
    }

    pub fn left(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "←",
            GlyphTier::Ascii => "<",
        }
    }

    pub fn right(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "→",
            GlyphTier::Ascii => ">",
        }
    }

    pub fn up(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "↑",
            GlyphTier::Ascii => "^",
        }
    }

    pub fn down(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "↓",
            GlyphTier::Ascii => "v",
        }
    }

    pub fn flow(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "→",
            GlyphTier::Ascii => "->",
        }
    }

    pub fn overflow(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "→",
            GlyphTier::Ascii => ">",
        }
    }

    pub fn ellipsis(self) -> &'static str {
        self.overflow()
    }

    pub fn elbow(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "⎿",
            GlyphTier::Ascii => "\\",
        }
    }

    pub fn minus(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "−",
            GlyphTier::Ascii => "-",
        }
    }

    pub fn corners(self) -> [&'static str; 4] {
        match self.glyph {
            GlyphTier::Blocks => ["╭", "╮", "╰", "╯"],
            GlyphTier::Ascii => ["+", "+", "+", "+"],
        }
    }

    pub fn vertical(self) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => "│",
            GlyphTier::Ascii => "|",
        }
    }

    pub fn checkbox(self, checked: bool) -> &'static str {
        match (self.glyph, checked) {
            (GlyphTier::Blocks, true) => "☑",
            (GlyphTier::Blocks, false) => "☐",
            (GlyphTier::Ascii, true) => "[x]",
            (GlyphTier::Ascii, false) => "[ ]",
        }
    }

    pub fn heavy_rule(self, width: u16) -> String {
        let unit = match self.glyph {
            GlyphTier::Blocks => "━",
            GlyphTier::Ascii => "=",
        };
        unit.repeat(usize::from(width))
    }

    pub fn rule(self, width: u16) -> String {
        let unit = match self.glyph {
            GlyphTier::Blocks => "─",
            GlyphTier::Ascii => "-",
        };
        unit.repeat(usize::from(width))
    }

    pub fn chrome_text(self, text: &str) -> Cow<'_, str> {
        if self.glyph == GlyphTier::Blocks {
            if !text.contains('·') {
                return Cow::Borrowed(text);
            }
            return Cow::Owned(text.replace(" · ", "  ").replace('·', " "));
        }
        if !text.contains(['·', '→', '…', '−', '─', '━', '│', '•', '›', '●']) {
            return Cow::Borrowed(text);
        }
        Cow::Owned(
            text.replace(" · ", "  ")
                .replace('·', "-")
                .replace('→', self.flow())
                .replace('…', "...")
                .replace(['−', '─'], "-")
                .replace('━', "=")
                .replace('│', "|")
                .replace('•', "-")
                .replace('›', ">")
                .replace('●', "*"),
        )
    }

    pub fn plasma_color(self, phase: f32, energy: f32) -> Option<Color> {
        if self.color == ColorTier::Mono {
            return None;
        }
        let phase = phase.rem_euclid(1.0);
        let energy = energy.clamp(0.0, 1.0);
        if self.color == ColorTier::Ansi16 {
            let role = if energy > 0.86 {
                Role::PlasmaCore
            } else if phase < 1.0 / 3.0 {
                Role::PlasmaPurple
            } else if phase < 2.0 / 3.0 {
                Role::PlasmaGreen
            } else {
                Role::PlasmaOrange
            };
            let color = role.ansi16();
            return Some(if self.light { on_light(color) } else { color });
        }
        let rgb = |role: Role| {
            if self.light {
                role.light_rgb()
            } else {
                role.rgb()
            }
        };
        let stops = [
            rgb(Role::PlasmaPurple),
            rgb(Role::PlasmaGreen),
            rgb(Role::PlasmaOrange),
        ];
        let scaled = phase * 3.0;
        let idx = (scaled.floor() as usize) % 3;
        let next = (idx + 1) % 3;
        let frac = scaled - scaled.floor();
        let t = 0.5 - 0.5 * (frac * std::f32::consts::PI).cos();
        let base = lerp_rgb(stops[idx], stops[next], t);
        let core = rgb(Role::PlasmaCore);
        let blended = if energy > 0.62 {
            let boost = ((energy - 0.62) / 0.38).clamp(0.0, 1.0);
            lerp_rgb(base, core, boost * 0.65)
        } else {
            let shade = if self.light {
                0.72 + 0.28 * (energy / 0.62)
            } else {
                0.42 + 0.58 * (energy / 0.62)
            };
            scale_rgb(base, shade)
        };
        match self.color {
            ColorTier::TrueColor => Some(Color::Rgb(blended.0, blended.1, blended.2)),
            ColorTier::Ansi256 => {
                Some(Color::Indexed(nearest_256(blended.0, blended.1, blended.2)))
            }
            ColorTier::Ansi16 | ColorTier::Mono => None,
        }
    }
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| -> u8 {
        let v = f32::from(x) + (f32::from(y) - f32::from(x)) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn scale_rgb(c: (u8, u8, u8), factor: f32) -> (u8, u8, u8) {
    let s = |v: u8| -> u8 { (f32::from(v) * factor).round().clamp(0.0, 255.0) as u8 };
    (s(c.0), s(c.1), s(c.2))
}

fn on_light(color: Color) -> Color {
    match color {
        Color::LightGreen => Color::Green,
        Color::LightYellow => Color::Yellow,
        Color::LightRed => Color::Red,
        Color::LightBlue => Color::Blue,
        Color::LightCyan => Color::Cyan,
        Color::LightMagenta => Color::Magenta,
        Color::Gray => Color::DarkGray,
        Color::DarkGray => Color::Gray,
        Color::White => Color::Black,
        other => other,
    }
}

pub fn nearest_256(red: u8, green: u8, blue: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let quantise = |value: u8| -> usize {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, level)| usize::from(value.abs_diff(**level)))
            .map_or(0, |(index, _)| index)
    };
    let (r, g, b) = (quantise(red), quantise(green), quantise(blue));
    let cube = 16 + 36 * r + 6 * g + b;
    let cube_rgb = (LEVELS[r], LEVELS[g], LEVELS[b]);
    let gray_index = {
        let average = (u16::from(red) + u16::from(green) + u16::from(blue)) / 3;
        ((average.saturating_sub(8)) / 10).min(23) as u8
    };
    let gray_level = 8 + u16::from(gray_index) * 10;
    let cube_distance = distance(cube_rgb, (red, green, blue));
    let gray_distance = distance(
        (gray_level as u8, gray_level as u8, gray_level as u8),
        (red, green, blue),
    );
    if gray_distance < cube_distance {
        232 + gray_index
    } else {
        cube as u8
    }
}

pub fn nearest_16(red: u8, green: u8, blue: u8) -> Color {
    const PALETTE: [(Color, (u8, u8, u8)); 16] = [
        (Color::Black, (0, 0, 0)),
        (Color::Red, (128, 0, 0)),
        (Color::Green, (0, 128, 0)),
        (Color::Yellow, (128, 128, 0)),
        (Color::Blue, (0, 0, 128)),
        (Color::Magenta, (128, 0, 128)),
        (Color::Cyan, (0, 128, 128)),
        (Color::Gray, (192, 192, 192)),
        (Color::DarkGray, (128, 128, 128)),
        (Color::LightRed, (255, 0, 0)),
        (Color::LightGreen, (0, 255, 0)),
        (Color::LightYellow, (255, 255, 0)),
        (Color::LightBlue, (0, 0, 255)),
        (Color::LightMagenta, (255, 0, 255)),
        (Color::LightCyan, (0, 255, 255)),
        (Color::White, (255, 255, 255)),
    ];
    PALETTE
        .iter()
        .min_by_key(|(_, rgb)| distance(*rgb, (red, green, blue)))
        .map_or(Color::Reset, |(color, _)| *color)
}

fn distance(left: (u8, u8, u8), right: (u8, u8, u8)) -> u32 {
    let channel = |a: u8, b: u8| {
        let delta = i32::from(a) - i32::from(b);
        (delta * delta) as u32
    };
    channel(left.0, right.0) + channel(left.1, right.1) + channel(left.2, right.2)
}

#[cfg(test)]
mod tests {
    use super::{ColorTier, GlyphTier, Role, Theme, nearest_256};
    use ratatui::style::{Color, Modifier};

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn color_tier_follows_the_environment() {
        assert_eq!(
            ColorTier::detect(&env(&[("NO_COLOR", "1")])),
            ColorTier::Mono
        );
        assert_eq!(
            ColorTier::detect(&env(&[("COLORTERM", "truecolor")])),
            ColorTier::TrueColor
        );
        assert_eq!(
            ColorTier::detect(&env(&[("TERM", "xterm-256color")])),
            ColorTier::Ansi256
        );
        assert_eq!(
            ColorTier::detect(&env(&[("JEV_COLOR", "16"), ("COLORTERM", "truecolor")])),
            ColorTier::Ansi16
        );
    }

    #[test]
    fn glyph_tier_falls_back_to_ascii_without_utf8() {
        assert_eq!(GlyphTier::detect(&env(&[("LANG", "C")])), GlyphTier::Ascii);
        assert_eq!(
            GlyphTier::detect(&env(&[("TERM", "linux")])),
            GlyphTier::Ascii
        );
        assert_eq!(
            GlyphTier::detect(&env(&[("LANG", "en_US.UTF-8")])),
            GlyphTier::Blocks
        );
        let ascii = Theme::new(ColorTier::Mono, GlyphTier::Ascii);
        assert_eq!(ascii.check(), "*");
        assert_eq!(ascii.cross(), "x");
        assert_eq!(ascii.spinner(160.0), "O");
    }

    #[test]
    fn truecolor_and_256_never_use_dim_modifier() {
        for tier in [ColorTier::TrueColor, ColorTier::Ansi256] {
            let theme = Theme::new(tier, GlyphTier::Blocks);
            for role in [Role::Dim, Role::Faint, Role::ComposerBorder] {
                assert!(!theme.style(role).add_modifier.contains(Modifier::DIM));
            }
        }
        let mono = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        assert!(mono.style(Role::Dim).add_modifier.contains(Modifier::DIM));
        assert!(
            mono.style(Role::Warning)
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn detect_reads_theme_opaque_and_hyperlinks() {
        let detected = Theme::detect(env(&[
            ("JEV_COLOR", "truecolor"),
            ("JEV_THEME", "light"),
            ("JEV_THEME_BACKGROUND", "opaque"),
            ("JEV_HYPERLINKS", "on"),
        ]));
        assert!(detected.light());
        assert!(detected.opaque());
        assert!(detected.links());
        assert_eq!(detected.background(), Some(Color::Rgb(255, 255, 255)));
    }

    #[test]
    fn plasma_color_covers_all_tiers() {
        let tc = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        assert!(matches!(tc.plasma_color(0.25, 0.8), Some(Color::Rgb(..))));
        let c256 = Theme::new(ColorTier::Ansi256, GlyphTier::Blocks);
        assert!(matches!(
            c256.plasma_color(0.5, 0.5),
            Some(Color::Indexed(..))
        ));
        let c16 = Theme::new(ColorTier::Ansi16, GlyphTier::Blocks);
        assert!(c16.plasma_color(0.8, 0.9).is_some());
        let mono = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        assert_eq!(mono.plasma_color(0.5, 0.5), None);
    }

    #[test]
    fn nearest_256_picks_gray_ramp_for_grays() {
        assert_eq!(nearest_256(128, 128, 128), 244);
        assert_eq!(nearest_256(255, 0, 0), 196);
    }
}
