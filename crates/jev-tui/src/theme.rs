use ratatui::style::{Color, Modifier, Style};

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
        let term = get("TERM").unwrap_or_default().trim().to_ascii_lowercase();
        if term == "dumb" {
            return Self::Mono;
        }
        if get("COLORTERM").is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("truecolor") || value.contains("24bit")
        }) {
            return Self::TrueColor;
        }
        if get("WT_SESSION").is_some_and(|value| !value.trim().is_empty()) {
            return Self::TrueColor;
        }
        if get("TERM_PROGRAM").is_some_and(|program| {
            matches!(
                program.trim().to_ascii_lowercase().as_str(),
                "iterm.app" | "ghostty" | "wezterm" | "vscode" | "hyper" | "warp" | "rio"
            )
        }) {
            return Self::TrueColor;
        }
        if term.contains("truecolor")
            || term.contains("24bit")
            || term.ends_with("-direct")
            || matches!(
                term.as_str(),
                "xterm-ghostty" | "xterm-kitty" | "alacritty" | "foot" | "wezterm" | "rio"
            )
        {
            return Self::TrueColor;
        }
        if term.contains("256") {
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
    Strong,
    Dim,
    Prompt,
    Accent,
    Warning,
    Success,
    Error,
    Code,
    Heading,
    Link,
    Quote,
    DiffAdd,
    DiffRemove,
    Border,
}

impl Role {
    fn rgb(self, light: bool) -> (u8, u8, u8) {
        match (self, light) {
            (Self::Primary | Self::Prompt | Self::Code, false) => (220, 220, 220),
            (Self::Primary | Self::Prompt | Self::Code, true) => (30, 30, 30),
            (Self::Strong, false) => (245, 245, 245),
            (Self::Strong, true) => (0, 0, 0),
            (Self::Dim | Self::Border, false) => (128, 128, 128),
            (Self::Dim | Self::Border, true) => (120, 120, 120),
            (Self::Quote, false) => (160, 160, 160),
            (Self::Quote, true) => (90, 90, 90),
            (Self::Accent, false) => (95, 200, 215),
            (Self::Accent, true) => (0, 120, 140),
            (Self::Link | Self::Heading, false) => (130, 170, 255),
            (Self::Link | Self::Heading, true) => (30, 80, 200),
            (Self::Warning, false) => (230, 190, 90),
            (Self::Warning, true) => (150, 100, 0),
            (Self::Success | Self::DiffAdd, false) => (120, 200, 120),
            (Self::Success | Self::DiffAdd, true) => (20, 120, 40),
            (Self::Error | Self::DiffRemove, false) => (235, 110, 110),
            (Self::Error | Self::DiffRemove, true) => (170, 30, 30),
        }
    }

    fn ansi16(self, light: bool) -> Color {
        let color = match self {
            Self::Primary | Self::Prompt | Self::Code | Self::Strong => Color::Reset,
            Self::Dim | Self::Border | Self::Quote => Color::DarkGray,
            Self::Accent => Color::Cyan,
            Self::Link | Self::Heading => Color::LightBlue,
            Self::Warning => Color::Yellow,
            Self::Success | Self::DiffAdd => Color::Green,
            Self::Error | Self::DiffRemove => Color::Red,
        };
        match (light, color) {
            (true, Color::LightBlue) => Color::Blue,
            (true, Color::DarkGray) => Color::Gray,
            _ => color,
        }
    }

    fn modifier(self) -> Modifier {
        match self {
            Self::Prompt | Self::Strong | Self::Heading => Modifier::BOLD,
            Self::Dim => Modifier::DIM,
            Self::Link => Modifier::UNDERLINED,
            Self::Quote => Modifier::ITALIC,
            _ => Modifier::empty(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Glyph {
    Pending,
    Awaiting,
    Generating,
    Running,
    Done,
    Failed,
    Denied,
    Prompt,
    Bar,
    Rule,
    Ellipsis,
    Arrow,
    Resume,
    Update,
    Bullet,
    Selected,
}

impl Glyph {
    fn text(self, tier: GlyphTier) -> &'static str {
        let (blocks, ascii) = match self {
            Self::Pending => ("○", "o"),
            Self::Awaiting => ("?", "?"),
            Self::Generating => ("◔", "~"),
            Self::Running => ("◐", "*"),
            Self::Done => ("✓", "+"),
            Self::Failed => ("✗", "x"),
            Self::Denied => ("⊘", "-"),
            Self::Prompt => ("›", ">"),
            Self::Bar => ("│", "|"),
            Self::Rule => ("─", "-"),
            Self::Ellipsis => ("…", "..."),
            Self::Arrow => ("→", "->"),
            Self::Resume => ("⤵", "^"),
            Self::Update => ("↳", ">"),
            Self::Bullet => ("•", "*"),
            Self::Selected => ("❯", ">"),
        };
        match tier {
            GlyphTier::Blocks => blocks,
            GlyphTier::Ascii => ascii,
        }
    }
}

const SPINNER_BLOCKS: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_ASCII: [&str; 4] = ["|", "/", "-", "\\"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Theme {
    color: ColorTier,
    glyph: GlyphTier,
    light: bool,
}

impl Theme {
    pub fn new(color: ColorTier, glyph: GlyphTier) -> Self {
        Self {
            color,
            glyph,
            light: false,
        }
    }

    pub fn detect(get: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            color: ColorTier::detect(&get),
            glyph: GlyphTier::detect(&get),
            light: light_background(&get),
        }
    }

    pub fn from_env() -> Self {
        Self::detect(|name| std::env::var(name).ok())
    }

    pub fn with_light(self, light: bool) -> Self {
        Self { light, ..self }
    }

    pub fn light(self) -> bool {
        self.light
    }

    pub fn color_tier(self) -> ColorTier {
        self.color
    }

    pub fn glyph_tier(self) -> GlyphTier {
        self.glyph
    }

    pub fn glyph(self, glyph: Glyph) -> &'static str {
        glyph.text(self.glyph)
    }

    pub fn spinner(self, frame: usize) -> &'static str {
        match self.glyph {
            GlyphTier::Blocks => SPINNER_BLOCKS[frame % SPINNER_BLOCKS.len()],
            GlyphTier::Ascii => SPINNER_ASCII[frame % SPINNER_ASCII.len()],
        }
    }

    pub fn fg(self, role: Role) -> Option<Color> {
        let (red, green, blue) = role.rgb(self.light);
        match self.color {
            ColorTier::Mono => None,
            _ if matches!(role, Role::Primary | Role::Prompt | Role::Code) => Some(Color::Reset),
            ColorTier::TrueColor => Some(Color::Rgb(red, green, blue)),
            ColorTier::Ansi256 => Some(Color::Indexed(nearest_256(red, green, blue))),
            ColorTier::Ansi16 => Some(role.ansi16(self.light)),
        }
    }

    pub fn style(self, role: Role) -> Style {
        let style = self
            .fg(role)
            .map_or_else(Style::default, |color| Style::default().fg(color));
        match (self.color, role) {
            (ColorTier::Mono, Role::Warning | Role::Error | Role::Accent) => {
                style.add_modifier(Modifier::BOLD)
            }
            _ => style.add_modifier(role.modifier()),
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
}

fn light_background(get: &impl Fn(&str) -> Option<String>) -> bool {
    if let Some(value) = get("JEV_THEME") {
        return value.eq_ignore_ascii_case("light");
    }
    get("COLORFGBG")
        .and_then(|value| value.rsplit(';').next().map(str::to_owned))
        .and_then(|background| background.trim().parse::<u8>().ok())
        .is_some_and(|background| background == 7 || background == 15)
}

pub fn nearest_256(red: u8, green: u8, blue: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let quantise = |value: u8| -> usize {
        LEVELS
            .iter()
            .enumerate()
            .min_by_key(|(_, level)| value.abs_diff(**level))
            .map_or(0, |(index, _)| index)
    };
    let (r, g, b) = (quantise(red), quantise(green), quantise(blue));
    let cube = 16 + 36 * r + 6 * g + b;
    let average = (u16::from(red) + u16::from(green) + u16::from(blue)) / 3;
    let gray_index = (average.saturating_sub(8) / 10).min(23);
    let gray = u8::try_from(8 + gray_index * 10).unwrap_or(u8::MAX);
    let cube_distance = distance((LEVELS[r], LEVELS[g], LEVELS[b]), (red, green, blue));
    let gray_distance = distance((gray, gray, gray), (red, green, blue));
    if gray_distance < cube_distance {
        u8::try_from(232 + gray_index).unwrap_or(u8::MAX)
    } else {
        u8::try_from(cube).unwrap_or(u8::MAX)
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
    let channel = |a: u8, b: u8| u32::from(a.abs_diff(b)).pow(2);
    channel(left.0, right.0) + channel(left.1, right.1) + channel(left.2, right.2)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(ascii.glyph(Glyph::Done), "+");
        assert_eq!(ascii.spinner(1), "/");
    }

    #[test]
    fn mono_keeps_warnings_visible_without_color() {
        let theme = Theme::new(ColorTier::Mono, GlyphTier::Blocks);
        assert_eq!(theme.fg(Role::Warning), None);
        assert!(
            theme
                .style(Role::Warning)
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn nearest_256_picks_gray_ramp_for_grays() {
        assert_eq!(nearest_256(128, 128, 128), 244);
        assert_eq!(nearest_256(255, 0, 0), 196);
    }
}
