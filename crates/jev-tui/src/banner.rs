use crate::app::SessionMeta;
use crate::layout::{clip_line, measure, one_line, short_dir};
use crate::theme::{ColorTier, GlyphTier, Role, Theme};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::f64::consts::TAU;
use unicode_segmentation::UnicodeSegmentation;

pub const ORB_WIDTH: usize = 14;
pub const ORB_HEIGHT: usize = 7;

const MARGIN: u16 = 1;

fn seconds(now_ms: f64) -> f64 {
    if now_ms.is_finite() {
        now_ms.max(0.0) / 1000.0
    } else {
        0.0
    }
}

fn phase_unit(sec: f64, cycles_per_sec: f64) -> f32 {
    (sec * cycles_per_sec).rem_euclid(1.0) as f32
}

fn phase_rad(sec: f64, rad_per_sec: f64) -> f32 {
    (sec * rad_per_sec).rem_euclid(TAU) as f32
}

pub fn orb_lines(now_ms: f64, theme: Theme) -> Vec<Line<'static>> {
    render_orb(ORB_WIDTH, ORB_HEIGHT, now_ms, theme)
}

pub fn mini_orb_lines(now_ms: f64, theme: Theme) -> Vec<Line<'static>> {
    render_orb(8, 4, now_ms, theme)
}

pub fn wordmark(now_ms: f64, theme: Theme) -> Vec<Span<'static>> {
    let letters = "jev code";
    if theme.color_tier() == ColorTier::Mono {
        return vec![Span::styled(
            letters,
            theme.style(Role::Primary).add_modifier(Modifier::BOLD),
        )];
    }
    let sec = seconds(now_ms);
    let sweep = phase_unit(sec, 0.22);
    let pulse = phase_rad(sec, 2.2);
    let total = letters.len() as f32;
    letters
        .chars()
        .enumerate()
        .map(|(i, ch)| {
            if ch == ' ' {
                return Span::raw(" ");
            }
            let phase = (i as f32 / total * 0.68 + sweep).rem_euclid(1.0);
            let energy = 0.74 + 0.18 * (pulse + i as f32 * 0.55).sin();
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if let Some(fg) = theme.plasma_color(phase, energy) {
                style = style.fg(fg);
            }
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

pub fn inline_mark(now_ms: f64, theme: Theme) -> Span<'static> {
    const FRAMES_BLOCKS: [&str; 4] = ["◈", "◉", "◎", "◉"];
    const FRAMES_ASCII: [&str; 4] = ["*", "o", "O", "o"];
    let ms = if now_ms.is_finite() {
        now_ms.max(0.0)
    } else {
        0.0
    };
    let sec = ms / 1000.0;
    let idx = ((ms.rem_euclid(4.0 * 260.0)) / 260.0) as usize % 4;
    let glyph = match theme.glyph_tier() {
        GlyphTier::Blocks => FRAMES_BLOCKS[idx],
        GlyphTier::Ascii => FRAMES_ASCII[idx],
    };
    let phase = phase_unit(sec, 0.22);
    let style = match theme.plasma_color(phase, 0.78) {
        Some(color) => Style::default().fg(color).add_modifier(Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::BOLD),
    };
    Span::styled(glyph, style)
}

pub fn shimmer(text: &str, now_ms: f64, theme: Theme) -> Vec<Span<'static>> {
    const SPEED: f64 = 55.0;
    const LEAD: usize = 4;
    let ms = if now_ms.is_finite() {
        now_ms.max(0.0)
    } else {
        0.0
    };
    let graphemes: Vec<&str> = text.graphemes(true).collect();
    let cycle = graphemes.len() + 2 * LEAD;
    let head = ((ms / SPEED) % (cycle as f64)) as usize;
    let base_phase = ((ms / 3600.0) % 1.0) as f32;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style = None;
    for (index, grapheme) in graphemes.iter().enumerate() {
        let from_head = (index + LEAD).abs_diff(head);
        let style = match from_head {
            0 | 1 => match theme.plasma_color(base_phase + index as f32 * 0.03, 0.85) {
                Some(color) => Style::default().fg(color).add_modifier(Modifier::BOLD),
                None => theme.style(Role::Primary).add_modifier(Modifier::BOLD),
            },
            2 | 3 => match theme.plasma_color(base_phase + index as f32 * 0.03, 0.55) {
                Some(color) => Style::default().fg(color),
                None => theme.style(Role::Primary),
            },
            _ => theme.style(Role::Dim),
        };
        if run_style != Some(style) {
            if let Some(done) = run_style.take() {
                spans.push(Span::styled(std::mem::take(&mut run), done));
            }
            run_style = Some(style);
        }
        run.push_str(grapheme);
    }
    if let Some(style) = run_style {
        spans.push(Span::styled(run, style));
    }
    spans
}

pub fn welcome_lines(
    meta: &SessionMeta,
    now_ms: f64,
    width: u16,
    max_height: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    if width < 10 || max_height == 0 {
        return Vec::new();
    }
    let inner = width.saturating_sub(2 * MARGIN).max(1);
    let indent = |line: Line<'static>| {
        let mut spans = vec![Span::raw(" ".repeat(usize::from(MARGIN)))];
        spans.extend(line.spans);
        clip_line(Line::from(spans), width, theme)
    };

    let mut title_spans = wordmark(now_ms, theme);
    let version = one_line(&meta.version);
    if !version.is_empty() {
        title_spans.push(Span::styled(
            format!(" {version}"),
            theme.style(Role::Faint),
        ));
    }
    if let Some(replay) = meta
        .replay
        .as_deref()
        .map(one_line)
        .filter(|r| !r.is_empty())
    {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(replay, theme.style(Role::Info)));
    }

    let meta_line = |room: u16| {
        let room = usize::from(room);
        let mut spans = Vec::new();
        let mut used = 0usize;
        let model = one_line(&meta.model);
        if !model.is_empty() {
            let shown = model.split_once('/').map_or(model.as_str(), |(_, m)| m);
            used = measure(shown);
            spans.push(Span::styled(shown.to_owned(), theme.style(Role::Dim)));
        }
        let dir_raw = one_line(&meta.workspace);
        if !dir_raw.is_empty() {
            let sep_w = if spans.is_empty() { 0 } else { 2 };
            if let Some(avail) = room.checked_sub(used + sep_w) {
                let full = short_dir(&dir_raw, usize::MAX, theme.overflow());
                let cap = (room / 2).max(14).min(avail);
                let dir = if measure(&full) <= avail {
                    Some(full)
                } else if avail >= 10 {
                    Some(short_dir(&dir_raw, cap, theme.overflow()))
                } else {
                    None
                };
                if let Some(dir) = dir
                    && measure(&dir) <= avail
                {
                    if sep_w > 0 {
                        spans.push(Span::raw("  "));
                    }
                    used += sep_w + measure(&dir);
                    spans.push(Span::styled(dir, theme.style(Role::Faint)));
                }
            }
        }
        if let Some(branch) = meta.branch.as_deref() {
            let branch = one_line(branch);
            let sep_w = if spans.is_empty() { 0 } else { 2 };
            if !branch.is_empty() && used + sep_w + measure(&branch) <= room {
                if sep_w > 0 {
                    spans.push(Span::raw("  "));
                }
                used += sep_w + measure(&branch);
                spans.push(Span::styled(branch, theme.style(Role::Info)));
            }
        }
        let perms = one_line(&meta.permissions);
        if !perms.is_empty() {
            let sep_w = if spans.is_empty() { 0 } else { 2 };
            if used + sep_w + measure(&perms) <= room {
                if sep_w > 0 {
                    spans.push(Span::raw("  "));
                }
                let role = if perms.eq_ignore_ascii_case("auto") {
                    Role::ModeOn
                } else {
                    Role::Faint
                };
                spans.push(Span::styled(perms, theme.style(role)));
            }
        }
        Line::from(spans)
    };

    let fit_shortcuts = |items: &[&str], room: u16| {
        let mut shortcuts: Vec<&str> = items.to_vec();
        while shortcuts.len() > 1 && measure(&shortcuts.join("   ")) > usize::from(room) {
            shortcuts.pop();
        }
        Line::from(Span::styled(
            shortcuts.join("   "),
            theme.style(Role::Faint),
        ))
    };

    let primary_shortcuts = ["/help", "! shell", "/show <path>", "/trace"];
    let secondary_shortcuts = ["ctrl+o expand", "pgup/pgdn scroll", "ctrl+c cancel"];

    if inner >= 50 && usize::from(max_height) >= ORB_HEIGHT {
        let orb = orb_lines(now_ms, theme);
        let gap = 3usize;
        let info_room = inner.saturating_sub((ORB_WIDTH + gap) as u16);
        let right: [Option<Line<'static>>; ORB_HEIGHT] = [
            None,
            Some(Line::from(title_spans)),
            Some(meta_line(info_room)),
            None,
            Some(fit_shortcuts(&primary_shortcuts, info_room)),
            Some(fit_shortcuts(&secondary_shortcuts, info_room)),
            None,
        ];
        return orb
            .into_iter()
            .zip(right)
            .map(|(art, info)| {
                let mut spans = art.spans;
                if let Some(info) = info {
                    spans.push(Span::raw(" ".repeat(gap)));
                    spans.extend(info.spans);
                }
                indent(Line::from(spans))
            })
            .collect();
    }

    if inner >= 32 && max_height >= 4 {
        let orb = mini_orb_lines(now_ms, theme);
        let gap = 2usize;
        let info_room = inner.saturating_sub((8 + gap) as u16);
        let right = [
            Some(Line::from(title_spans)),
            Some(meta_line(info_room)),
            Some(fit_shortcuts(&primary_shortcuts, info_room)),
            Some(fit_shortcuts(&secondary_shortcuts, info_room)),
        ];
        return orb
            .into_iter()
            .zip(right)
            .map(|(art, info)| {
                let mut spans = art.spans;
                if let Some(info) = info {
                    spans.push(Span::raw(" ".repeat(gap)));
                    spans.extend(info.spans);
                }
                indent(Line::from(spans))
            })
            .collect();
    }

    let mut head = vec![inline_mark(now_ms, theme), Span::raw(" ")];
    head.extend(title_spans);
    let mut rows = vec![
        indent(Line::from(head)),
        indent(meta_line(inner)),
        indent(fit_shortcuts(&primary_shortcuts, inner)),
    ];
    rows.truncate(usize::from(max_height));
    rows
}

#[derive(Clone, Copy)]
struct OrbPhase {
    hot_x: f32,
    hot_y: f32,
    breathe: f32,
    swirl: f32,
    wobble1: f32,
    wobble2: f32,
    wave1: f32,
    wave2: f32,
    wave3: f32,
    wave4: f32,
    phase_shift: f32,
}

impl OrbPhase {
    fn at(now_ms: f64) -> Self {
        let sec = seconds(now_ms);
        Self {
            hot_x: (-0.14 + 0.28 * (sec * 1.35).rem_euclid(TAU).cos()) as f32,
            hot_y: (-0.16 + 0.24 * (sec * 1.75).rem_euclid(TAU).sin()) as f32,
            breathe: (0.032 * (sec * 1.85).rem_euclid(TAU).sin()) as f32,
            swirl: phase_rad(sec, 1.35),
            wobble1: phase_rad(sec, 2.20),
            wobble2: phase_rad(sec, 2.85),
            wave1: phase_rad(sec, 2.15),
            wave2: phase_rad(sec, 1.80),
            wave3: phase_rad(sec, 1.45),
            wave4: phase_rad(sec, 3.10),
            phase_shift: phase_unit(sec, 0.18),
        }
    }
}

#[derive(Clone, Copy)]
struct Sample {
    inside: bool,
    phase: f32,
    energy: f32,
}

fn sample_pixel(nx: f32, ny: f32, p: OrbPhase) -> Sample {
    let dist = (nx * nx + ny * ny).sqrt();
    let angle = ny.atan2(nx);

    let wobble = 0.030 * (3.0 * angle + p.wobble1).sin() + 0.022 * (2.0 * angle - p.wobble2).cos();
    let radius = 0.925 + p.breathe + wobble;

    if dist > radius {
        return Sample {
            inside: false,
            phase: 0.0,
            energy: 0.0,
        };
    }

    let r_norm = (dist / radius).clamp(0.0, 1.0);
    let z = (1.0 - r_norm * r_norm).max(0.0).sqrt();
    let twist = angle + (0.95 * (1.0 - r_norm) + 0.30) * p.swirl.sin() + 0.48 * z;
    let dome = 0.54 + 0.66 * z;
    let sx = (r_norm * twist.cos()) / dome;
    let sy = (r_norm * twist.sin()) / dome;

    let wx = sx + 0.34 * (sy * 2.7 + p.wave1).sin();
    let wy = sy + 0.34 * (sx * 2.7 - p.wave2).cos();
    let field = (wx * 3.1 + p.wave1).sin()
        + (wy * 2.9 - p.wave2).sin()
        + ((wx - wy) * 2.35 + p.wave3).sin()
        + (r_norm * 4.5 - p.wave4).sin();

    let filament = (field * 0.25).abs();
    let phase = ((field * 0.17 + 0.5) + p.phase_shift + 0.16 * z).rem_euclid(1.0);

    let core_dist = ((nx - p.hot_x).powi(2) + (ny - p.hot_y).powi(2)).sqrt();
    let core = (1.0 - (core_dist * 1.45).min(1.0)).powf(1.55);
    let fresnel = r_norm.powf(2.6) * 0.36;
    let energy = (0.06 + z * 0.22 + filament * 0.54 + core * 0.52 + fresnel).clamp(0.0, 1.0);

    Sample {
        inside: true,
        phase,
        energy,
    }
}

fn render_orb(cols: usize, rows: usize, now_ms: f64, theme: Theme) -> Vec<Line<'static>> {
    let p = OrbPhase::at(now_ms);
    let use_halfblocks = theme.glyph_tier() == GlyphTier::Blocks
        && matches!(
            theme.color_tier(),
            ColorTier::TrueColor | ColorTier::Ansi256
        );

    let mut out = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(cols);
        for col in 0..cols {
            let nx = ((col as f32 + 0.5) / cols as f32) * 2.0 - 1.0;
            let ny_top = ((row as f32 * 2.0 + 0.5) / (rows as f32 * 2.0)) * 2.0 - 1.0;
            let ny_bot = ((row as f32 * 2.0 + 1.5) / (rows as f32 * 2.0)) * 2.0 - 1.0;
            let top = sample_pixel(nx, ny_top, p);
            let bot = sample_pixel(nx, ny_bot, p);
            let (ch, style) = if use_halfblocks {
                halfblock_cell(top, bot, theme)
            } else {
                density_cell(combine_subpixels(top, bot), theme)
            };
            push_merged(&mut spans, ch, style);
        }
        out.push(Line::from(spans));
    }
    out
}

fn combine_subpixels(top: Sample, bot: Sample) -> Sample {
    match (top.inside, bot.inside) {
        (true, true) => Sample {
            inside: true,
            phase: if top.energy >= bot.energy {
                top.phase
            } else {
                bot.phase
            },
            energy: (top.energy + bot.energy) * 0.5,
        },
        (true, false) => Sample {
            inside: true,
            phase: top.phase,
            energy: top.energy * 0.65,
        },
        (false, true) => Sample {
            inside: true,
            phase: bot.phase,
            energy: bot.energy * 0.65,
        },
        (false, false) => Sample {
            inside: false,
            phase: 0.0,
            energy: 0.0,
        },
    }
}

fn halfblock_cell(top: Sample, bot: Sample, theme: Theme) -> (&'static str, Style) {
    match (top.inside, bot.inside) {
        (true, true) => {
            let fg = theme.plasma_color(top.phase, top.energy);
            let bg = theme.plasma_color(bot.phase, bot.energy);
            if fg == bg {
                (
                    "█",
                    fg.map_or_else(Style::default, |c| Style::default().fg(c)),
                )
            } else {
                let mut style = Style::default();
                if let Some(c) = fg {
                    style = style.fg(c);
                }
                if let Some(c) = bg {
                    style = style.bg(c);
                }
                ("▀", style)
            }
        }
        (true, false) => (
            "▀",
            theme
                .plasma_color(top.phase, top.energy)
                .map_or_else(Style::default, |c| Style::default().fg(c)),
        ),
        (false, true) => (
            "▄",
            theme
                .plasma_color(bot.phase, bot.energy)
                .map_or_else(Style::default, |c| Style::default().fg(c)),
        ),
        (false, false) => (" ", Style::default()),
    }
}

fn density_cell(sample: Sample, theme: Theme) -> (&'static str, Style) {
    const BLOCKS: [&str; 4] = ["░", "▒", "▓", "█"];
    const ASCII: [&str; 6] = [".", ":", "+", "*", "#", "@"];

    if !sample.inside {
        return (" ", Style::default());
    }

    let ch = match theme.glyph_tier() {
        GlyphTier::Blocks => {
            let idx = ((sample.energy * 3.99) as usize).min(BLOCKS.len() - 1);
            BLOCKS[idx]
        }
        GlyphTier::Ascii => {
            let idx = ((sample.energy * 5.99) as usize).min(ASCII.len() - 1);
            ASCII[idx]
        }
    };
    let mut style = match theme.plasma_color(sample.phase, sample.energy) {
        Some(c) => Style::default().fg(c),
        None => Style::default(),
    };
    if sample.energy > 0.72 {
        style = style.add_modifier(Modifier::BOLD);
    } else if sample.energy < 0.34 && theme.color_tier() == ColorTier::Mono {
        style = style.add_modifier(Modifier::DIM);
    }
    (ch, style)
}

fn push_merged(spans: &mut Vec<Span<'static>>, ch: &'static str, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(ch);
        return;
    }
    spans.push(Span::styled(ch.to_owned(), style));
}

#[cfg(test)]
mod tests {
    use super::{ORB_HEIGHT, ORB_WIDTH, mini_orb_lines, orb_lines, shimmer, welcome_lines};
    use crate::app::SessionMeta;
    use crate::layout::measured;
    use crate::theme::{ColorTier, GlyphTier, Theme};

    #[test]
    fn orb_renders_full_mini_and_ascii_without_unicode() {
        let tc = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let full = orb_lines(1200.0, tc);
        assert_eq!(full.len(), ORB_HEIGHT);
        assert!(full.iter().all(|line| measured(line) == ORB_WIDTH));

        let mini = mini_orb_lines(1200.0, tc);
        assert_eq!(mini.len(), 4);
        assert!(mini.iter().all(|line| measured(line) == 8));

        let ascii = Theme::new(ColorTier::Ansi16, GlyphTier::Ascii);
        let ascii_orb = orb_lines(500.0, ascii);
        let joined: String = ascii_orb.iter().map(ToString::to_string).collect();
        assert!(joined.is_ascii(), "{joined}");
    }

    #[test]
    fn welcome_banner_adapts_to_wide_medium_and_narrow_widths() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let meta = SessionMeta {
            version: "0.4.0".to_owned(),
            model: "typesafe/jev-v1".to_owned(),
            workspace: "/tmp/demo".to_owned(),
            branch: Some("main".to_owned()),
            permissions: "ask".to_owned(),
            replay: None,
        };
        let wide = welcome_lines(&meta, 500.0, 90, 20, theme);
        assert_eq!(wide.len(), ORB_HEIGHT);
        let wide_text: String = wide
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(wide_text.contains("jev code 0.4.0"), "{wide_text}");
        assert!(wide_text.contains("jev-v1"), "{wide_text}");
        assert!(wide_text.contains("/help"), "{wide_text}");
        assert!(wide_text.contains("ctrl+o expand"), "{wide_text}");

        let medium = welcome_lines(&meta, 500.0, 40, 20, theme);
        assert_eq!(medium.len(), 4);

        let narrow = welcome_lines(&meta, 500.0, 26, 20, theme);
        assert_eq!(narrow.len(), 3);
    }

    #[test]
    fn shimmer_preserves_full_text() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let spans = shimmer("running bash", 220.0, theme);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "running bash");
        assert!(spans.len() > 1);
    }
}
