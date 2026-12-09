use crate::highlight::Highlighter;
use crate::layout::{
    blank, clip_line, expand_tabs, is_clean, measure, measured, sanitise, wrap_spans,
};
use crate::link;
use crate::theme::{GlyphTier, Role, Theme};
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
    TextMergeWithOffset,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::borrow::Cow;

pub const PROSE_WIDTH: u16 = 120;

pub fn render(text: &str, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let viewport = u16::try_from(width.max(8)).unwrap_or(u16::MAX);
    render_with(text, theme, viewport, viewport.min(PROSE_WIDTH))
}

pub fn render_full_width(text: &str, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let viewport = u16::try_from(width.max(8)).unwrap_or(u16::MAX);
    render_with(text, theme, viewport, viewport)
}

fn render_with(text: &str, theme: Theme, viewport: u16, prose: u16) -> Vec<Line<'static>> {
    let source = if is_clean(text) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(sanitise(text))
    };
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_GFM);
    if theme.glyph_tier() == GlyphTier::Blocks {
        options.insert(Options::ENABLE_SMART_PUNCTUATION);
    }
    let mut emitter = Emitter {
        theme,
        width: viewport,
        prose_width: prose,
        raw: Vec::new(),
        inline: Vec::new(),
        prefix: Vec::new(),
        modifiers: Modifier::empty(),
        strong: 0,
        heading_bold: false,
        links: Vec::new(),
        containers: Vec::new(),
        quote: 0,
        callout: None,
        quote_fresh: false,
        code: None,
        table: None,
    };
    let events = Parser::new_ext(&source, options).into_offset_iter();
    for (event, _) in TextMergeWithOffset::new(events) {
        emitter.event(event);
    }
    emitter.finish()
}

fn trim_url_punctuation(raw: &str) -> &str {
    let (mut parens, mut brackets) = (0, 0);
    let mut end = 0;
    for (i, ch) in raw.char_indices() {
        match ch {
            '(' => parens += 1,
            '[' => brackets += 1,
            ')' if parens > 0 => parens -= 1,
            ']' if brackets > 0 => brackets -= 1,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '\'' => continue,
            _ => {}
        }
        end = i + ch.len_utf8();
    }
    &raw[..end]
}

enum Raw {
    Wrap {
        lead: Vec<Span<'static>>,
        hang: Vec<Span<'static>>,
        spans: Vec<Span<'static>>,
    },
    Fixed(Vec<Line<'static>>),
    Blank,
    Rule,
    Heading {
        spans: Vec<Span<'static>>,
        heavy: bool,
    },
    CalloutTop(Callout),
    CalloutGap(Callout),
    CalloutBottom(Callout),
}

#[derive(Debug, Clone, Copy)]
struct Callout {
    label: &'static str,
    role: Role,
}

impl Callout {
    fn of(kind: BlockQuoteKind) -> Self {
        let (label, role) = match kind {
            BlockQuoteKind::Note => ("note", Role::Info),
            BlockQuoteKind::Tip => ("tip", Role::Info),
            BlockQuoteKind::Important => ("important", Role::Info),
            BlockQuoteKind::Warning => ("warning", Role::FeedbackWarning),
            BlockQuoteKind::Caution => ("caution", Role::FeedbackError),
        };
        Self { label, role }
    }

    fn named(text: &str) -> Option<Self> {
        let kind = match text
            .trim()
            .trim_end_matches(':')
            .to_ascii_lowercase()
            .as_str()
        {
            "note" => BlockQuoteKind::Note,
            "tip" => BlockQuoteKind::Tip,
            "important" => BlockQuoteKind::Important,
            "warning" => BlockQuoteKind::Warning,
            "caution" => BlockQuoteKind::Caution,
            _ => return None,
        };
        Some(Self::of(kind))
    }
}

#[derive(Debug)]
enum Container {
    Quote,
    List {
        ordered: bool,
        next: u64,
        marker_pending: bool,
        marker_width: usize,
    },
}

#[derive(Debug)]
struct TableState {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    header_rows: usize,
    current: Vec<Vec<Span<'static>>>,
}

struct Emitter {
    theme: Theme,
    width: u16,
    prose_width: u16,
    raw: Vec<Raw>,
    inline: Vec<Span<'static>>,
    prefix: Vec<Span<'static>>,
    modifiers: Modifier,
    strong: usize,
    heading_bold: bool,
    links: Vec<(String, usize)>,
    containers: Vec<Container>,
    quote: usize,
    callout: Option<Callout>,
    quote_fresh: bool,
    code: Option<(Option<String>, String)>,
    table: Option<TableState>,
}

impl Emitter {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if let Some((_, code)) = &mut self.code {
                    code.push_str(&text);
                    return;
                }
                self.push_text(&text);
            }
            Event::Code(text) => {
                let mut style = self
                    .theme
                    .style(Role::InlineCode)
                    .add_modifier(self.inline_modifiers());
                if !self.links.is_empty() {
                    let link_style = self.theme.style(Role::Link);
                    if let Some(fg) = link_style.fg {
                        style = style.fg(fg);
                    }
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                let clean = if is_clean(&text) {
                    text.into_string()
                } else {
                    sanitise(&text)
                };
                let clean = if clean.contains('\t') {
                    clean.replace('\t', " ")
                } else {
                    clean
                };
                self.inline.push(Span::styled(clean, style));
            }
            Event::SoftBreak => {
                self.inline.push(Span::raw(" "));
            }
            Event::HardBreak => {
                if self.table.is_some() {
                    self.inline.push(Span::raw("\n"));
                } else {
                    self.flush();
                    self.prefix = self.build_prefix(false);
                }
            }
            Event::Rule => {
                self.flush();
                self.raw.push(Raw::Rule);
                self.push_gap();
            }
            Event::TaskListMarker(checked) => {
                let role = if checked { Role::Done } else { Role::Faint };
                let glyph = format!("{} ", self.theme.checkbox(checked));
                let width = measure(&glyph);
                if let Some(Container::List { marker_width, .. }) = self
                    .containers
                    .iter_mut()
                    .rev()
                    .find(|c| matches!(c, Container::List { .. }))
                {
                    *marker_width = width;
                }
                let mark = Span::styled(glyph, self.theme.style(role));
                if self.has_list()
                    && let Some(last) = self.prefix.last_mut()
                {
                    *last = mark;
                } else {
                    self.prefix.push(mark);
                }
            }
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.push_text(&text);
            }
            Event::InlineHtml(raw) => {
                if is_html_break(&raw) {
                    if self.table.is_some() {
                        self.inline.push(Span::raw("\n"));
                    } else {
                        self.flush();
                        self.prefix = self.build_prefix(false);
                    }
                } else if is_literal_angle_token(&raw) {
                    self.push_text(&raw);
                }
            }
            Event::Html(raw) => {
                if is_html_break(&raw) {
                    if self.table.is_some() {
                        self.inline.push(Span::raw("\n"));
                    } else {
                        self.flush();
                        self.prefix = self.build_prefix(false);
                    }
                }
            }
            Event::FootnoteReference(label) => {
                self.push_text(&format!("[{label}]"));
            }
        }
    }

    fn inline_modifiers(&self) -> Modifier {
        let mut mods = self.modifiers;
        if self.strong > 0 || self.heading_bold {
            mods |= Modifier::BOLD;
        }
        mods
    }

    fn has_list(&self) -> bool {
        self.containers
            .iter()
            .any(|c| matches!(c, Container::List { .. }))
    }

    fn build_prefix(&self, emit_marker: bool) -> Vec<Span<'static>> {
        let last_list = self
            .containers
            .iter()
            .rposition(|c| matches!(c, Container::List { .. }));
        let mut spans = Vec::new();
        let mut quote_depth = 0usize;
        for (index, container) in self.containers.iter().enumerate() {
            match container {
                Container::Quote => {
                    spans.push(self.bar(quote_depth == 0));
                    quote_depth += 1;
                }
                Container::List {
                    ordered,
                    next,
                    marker_pending,
                    marker_width,
                } => {
                    if emit_marker && *marker_pending && last_list == Some(index) {
                        let marker = if *ordered {
                            format!("{next}. ")
                        } else {
                            format!("{} ", self.theme.bullet())
                        };
                        spans.push(Span::styled(marker, self.theme.style(Role::Faint)));
                    } else {
                        spans.push(Span::raw(" ".repeat(*marker_width)));
                    }
                }
            }
        }
        spans
    }

    fn consume_list_markers(&mut self) {
        for container in &mut self.containers {
            if let Container::List { marker_pending, .. } = container {
                *marker_pending = false;
            }
        }
    }

    fn push_gap(&mut self) {
        match self.callout {
            Some(callout) if self.quote > 0 => self.raw.push(Raw::CalloutGap(callout)),
            _ => self.raw.push(Raw::Blank),
        }
    }

    fn wrap_fixed_block(&mut self, lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
        if self.containers.is_empty() {
            return lines;
        }
        let lead = self.build_prefix(true);
        self.consume_list_markers();
        let hang = self.build_prefix(false);
        lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                let mut spans = if index == 0 {
                    lead.clone()
                } else {
                    hang.clone()
                };
                spans.extend(line.spans);
                Line::from(spans).style(line.style)
            })
            .collect()
    }

    fn container_prefix_width(&self) -> u16 {
        let cols: usize = self
            .build_prefix(false)
            .iter()
            .map(|span| measure(span.content.as_ref()))
            .sum();
        u16::try_from(cols).unwrap_or(u16::MAX)
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.prefix = self.build_prefix(true);
            }
            Tag::Heading { .. } => {
                self.flush();
                self.prefix = self.build_prefix(true);
                self.heading_bold = true;
            }
            Tag::BlockQuote(kind) => {
                self.flush();
                if self.quote == 0 {
                    self.callout = kind.map(Callout::of);
                    self.quote_fresh = self.callout.is_none();
                    if let Some(callout) = self.callout {
                        self.raw.push(Raw::CalloutTop(callout));
                    }
                }
                self.quote = self.quote.saturating_add(1);
                self.containers.push(Container::Quote);
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let token = info
                            .split([' ', ',', '{'])
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        (!token.is_empty()).then_some(token)
                    }
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((language, String::new()));
            }
            Tag::List(start) => {
                self.flush();
                let ordered = start.is_some();
                let next = start.unwrap_or(1);
                let marker_width = if ordered {
                    measure(&format!("{next}. "))
                } else {
                    measure(&format!("{} ", self.theme.bullet()))
                };
                self.containers.push(Container::List {
                    ordered,
                    next,
                    marker_pending: false,
                    marker_width,
                });
            }
            Tag::Item => {
                self.flush();
                let bullet = self.theme.bullet();
                if let Some(Container::List {
                    ordered,
                    next,
                    marker_pending,
                    marker_width,
                }) = self
                    .containers
                    .iter_mut()
                    .rev()
                    .find(|c| matches!(c, Container::List { .. }))
                {
                    *marker_pending = true;
                    *marker_width = if *ordered {
                        measure(&format!("{next}. "))
                    } else {
                        measure(&format!("{bullet} "))
                    };
                }
                self.prefix = self.build_prefix(true);
            }
            Tag::Table(alignments) => {
                self.flush();
                self.table = Some(TableState {
                    alignments,
                    rows: Vec::new(),
                    header_rows: 0,
                    current: Vec::new(),
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.current.clear();
                }
            }
            Tag::TableCell => {
                self.inline.clear();
            }
            Tag::Emphasis => self.modifiers.insert(Modifier::ITALIC),
            Tag::Strong => self.strong += 1,
            Tag::Strikethrough => self.modifiers.insert(Modifier::CROSSED_OUT),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.modifiers.insert(Modifier::UNDERLINED);
                self.links
                    .push((sanitise(&dest_url).replace('\t', " "), self.inline.len()));
            }
            Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.push_gap();
            }
            TagEnd::Heading(level) => {
                if self.containers.is_empty()
                    && matches!(level, HeadingLevel::H1 | HeadingLevel::H2)
                {
                    self.prefix.clear();
                    self.raw.push(Raw::Heading {
                        spans: std::mem::take(&mut self.inline),
                        heavy: level == HeadingLevel::H1,
                    });
                } else {
                    self.flush();
                }
                self.heading_bold = false;
                self.push_gap();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                if let Some(pos) = self
                    .containers
                    .iter()
                    .rposition(|c| matches!(c, Container::Quote))
                {
                    self.containers.remove(pos);
                }
                self.quote = self.quote.saturating_sub(1);
                if self.quote == 0 {
                    self.quote_fresh = false;
                    if let Some(callout) = self.callout.take() {
                        while matches!(self.raw.last(), Some(Raw::CalloutGap(_) | Raw::Blank)) {
                            self.raw.pop();
                        }
                        self.raw.push(Raw::CalloutBottom(callout));
                    }
                }
                self.push_gap();
            }
            TagEnd::CodeBlock => {
                if let Some((language, code)) = self.code.take() {
                    let body = code.strip_suffix('\n').unwrap_or(&code);
                    let block_width = self
                        .width
                        .saturating_sub(self.container_prefix_width())
                        .max(1);
                    let lines = if body.is_empty() {
                        Vec::new()
                    } else {
                        let mut hl =
                            Highlighter::new(language.as_deref().unwrap_or_default(), self.theme);
                        hl.block(body, block_width.saturating_sub(2).max(1))
                    };
                    let lines = self.wrap_fixed_block(panel(
                        lines,
                        language.as_deref(),
                        block_width,
                        self.theme,
                    ));
                    self.raw.push(Raw::Fixed(lines));
                    self.push_gap();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                if let Some(pos) = self
                    .containers
                    .iter()
                    .rposition(|c| matches!(c, Container::List { .. }))
                {
                    self.containers.remove(pos);
                }
                if !self.has_list() {
                    self.push_gap();
                }
            }
            TagEnd::Item => {
                self.flush();
                if let Some(Container::List {
                    ordered,
                    next,
                    marker_pending,
                    ..
                }) = self
                    .containers
                    .iter_mut()
                    .rev()
                    .find(|c| matches!(c, Container::List { .. }))
                {
                    *marker_pending = false;
                    if *ordered {
                        *next = next.saturating_add(1);
                    }
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.render_table(table);
                    self.push_gap();
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    if !table.current.is_empty() {
                        table.rows.push(std::mem::take(&mut table.current));
                    }
                    table.header_rows = table.rows.len().max(1);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table
                    && !table.current.is_empty()
                {
                    table.rows.push(std::mem::take(&mut table.current));
                }
            }
            TagEnd::TableCell => {
                let mut cell = std::mem::take(&mut self.inline);
                for span in &mut cell {
                    if span.content.contains('\t') {
                        span.content = expand_tabs(&span.content).into();
                    }
                }
                trim_cell_spans(&mut cell);
                if let Some(table) = &mut self.table {
                    table.current.push(cell);
                }
            }
            TagEnd::Emphasis => self.modifiers.remove(Modifier::ITALIC),
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Strikethrough => self.modifiers.remove(Modifier::CROSSED_OUT),
            TagEnd::Link | TagEnd::Image => {
                if let Some((url, start)) = self.links.pop() {
                    if self.links.is_empty() {
                        self.modifiers.remove(Modifier::UNDERLINED);
                    }
                    self.close_link(&url, start);
                } else {
                    self.modifiers.remove(Modifier::UNDERLINED);
                }
            }
            TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::HtmlBlock
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        let text = if is_clean(text) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(sanitise(text))
        };
        if !self.links.is_empty() {
            self.push_plain(&text);
            return;
        }
        let mut rest = text.as_ref();
        while let Some(at) = [rest.find("https://"), rest.find("http://")]
            .into_iter()
            .flatten()
            .min()
        {
            let (before, tail) = rest.split_at(at);
            let end = tail
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '`'))
                .unwrap_or(tail.len());
            let url = trim_url_punctuation(&tail[..end]);
            self.push_plain(before);
            if link::clickable(url) {
                let style = self
                    .theme
                    .style(Role::Link)
                    .add_modifier(self.inline_modifiers());
                let content = if self.theme.links() {
                    link::mark(url, url)
                } else {
                    url.to_owned()
                };
                self.inline.push(Span::styled(content, style));
            } else {
                self.push_plain(url);
            }
            rest = &tail[url.len()..];
        }
        self.push_plain(rest);
    }

    fn push_plain(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let text: Cow<'_, str> = if self.table.is_none() && text.contains('\t') {
            Cow::Owned(text.replace('\t', " "))
        } else {
            Cow::Borrowed(text)
        };
        let role = if !self.links.is_empty() {
            Role::Link
        } else if self.strong > 0 {
            Role::ProseStrong
        } else {
            Role::Primary
        };
        let style = self.theme.style(role).add_modifier(self.inline_modifiers());
        let floor = self.links.last().map_or(0, |(_, start)| *start);
        if self.inline.len() > floor
            && let Some(last) = self.inline.last_mut()
            && last.style == style
            && !link::marked(&last.content)
        {
            last.content.to_mut().push_str(&text);
            return;
        }
        self.inline.push(Span::styled(text.into_owned(), style));
    }

    fn close_link(&mut self, url: &str, start: usize) {
        if url.is_empty() || url == "#" {
            return;
        }
        let start = start.min(self.inline.len());
        let text: String = self.inline[start..]
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        let clickable = self.theme.links() && link::clickable(url);
        if clickable {
            for span in &mut self.inline[start..] {
                span.content = link::mark(&span.content, url).into();
            }
        }
        if text.trim() == url {
            return;
        }
        let shown = if clickable { link::host(url) } else { url };
        self.inline.push(Span::styled(
            format!(" ({shown})"),
            self.theme.style(Role::Faint),
        ));
    }

    fn bar(&self, outer: bool) -> Span<'static> {
        let role = if outer {
            self.callout.map_or(Role::Faint, |callout| callout.role)
        } else {
            Role::Faint
        };
        Span::styled(
            format!("{} ", self.theme.vertical()),
            self.theme.style(role),
        )
    }

    fn open_named_callout(&mut self) {
        self.quote_fresh = false;
        let Some(first) = self.inline.first() else {
            return;
        };
        if !first.style.add_modifier.contains(Modifier::BOLD) {
            return;
        }
        let Some(callout) = Callout::named(&first.content) else {
            return;
        };
        self.inline.remove(0);
        if let Some(next) = self.inline.first_mut() {
            let trimmed = next.content.trim_start_matches([':', ' ']).to_owned();
            next.content = trimmed.into();
        }
        self.callout = Some(callout);
        self.raw.push(Raw::CalloutTop(callout));
        let bar = format!("{} ", self.theme.vertical());
        if let Some(span) = self.prefix.iter_mut().find(|span| span.content == bar) {
            span.style = self.theme.style(callout.role);
        }
    }

    fn flush(&mut self) {
        if self.quote_fresh && self.quote > 0 && !self.inline.is_empty() {
            self.open_named_callout();
        }
        if self.inline.is_empty() {
            self.prefix.clear();
            return;
        }
        let lead = std::mem::take(&mut self.prefix);
        self.consume_list_markers();
        let bar = format!("{} ", self.theme.vertical());
        let hang = lead
            .iter()
            .map(|span| {
                if span.content.as_ref() == bar {
                    return span.clone();
                }
                Span::raw(" ".repeat(measure(span.content.as_ref())))
            })
            .collect();
        self.raw.push(Raw::Wrap {
            lead,
            hang,
            spans: std::mem::take(&mut self.inline),
        });
    }

    fn render_table(&mut self, table: TableState) {
        if table.rows.is_empty() {
            return;
        }
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let block_width = self
            .width
            .saturating_sub(self.container_prefix_width())
            .max(1);
        let available = usize::from(block_width);
        let pad = usize::from(available > columns * 4);
        let chrome = 1 + columns * (1 + 2 * pad);
        let budget = available.saturating_sub(chrome);
        let mut widths: Vec<usize> = (0..columns)
            .map(|column| {
                table
                    .rows
                    .iter()
                    .map(|row| row.get(column).map_or(0, |cell| cell_width(cell)))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        for floor in [12usize, 3usize, 1usize] {
            while widths.iter().sum::<usize>() > budget && widths.iter().any(|w| *w > floor) {
                if let Some(widest) = widths
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, w)| **w)
                    .map(|(index, _)| index)
                {
                    widths[widest] = widths[widest].saturating_sub(1);
                }
            }
        }
        let border_style = self.theme.style(Role::Faint);
        let (tl, tm, tr, ml, mm, mr, bl, bm, br, v) = match self.theme.glyph_tier() {
            GlyphTier::Blocks => ("╭", "┬", "╮", "├", "┼", "┤", "╰", "┴", "╯", "│"),
            GlyphTier::Ascii => ("+", "+", "+", "+", "+", "+", "+", "+", "+", "|"),
        };
        let border_line = |left: &str, mid: &str, right: &str| {
            let inner = widths
                .iter()
                .map(|w| {
                    let cells = u16::try_from(w + 2 * pad).unwrap_or(u16::MAX);
                    self.theme.rule(cells)
                })
                .collect::<Vec<_>>()
                .join(mid);
            clip_line(
                Line::from(Span::styled(format!("{left}{inner}{right}"), border_style)),
                block_width,
                self.theme,
            )
        };
        let rendered_rows: Vec<(bool, Vec<Vec<Line<'static>>>)> = table
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let header = index < table.header_rows;
                let cells = (0..columns)
                    .map(|column| {
                        let cell_spans = row.get(column).map_or(&[][..], Vec::as_slice);
                        wrap_cell_spans(cell_spans, widths[column], header, block_width, self.theme)
                    })
                    .collect();
                (header, cells)
            })
            .collect();
        let side_pad = " ".repeat(pad);
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(border_line(tl, tm, tr));
        for (index, (header, cells)) in rendered_rows.iter().enumerate() {
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for line_index in 0..height {
                let mut spans = vec![Span::styled(v, border_style)];
                for (column, cell) in cells.iter().enumerate() {
                    if !side_pad.is_empty() {
                        spans.push(Span::raw(side_pad.clone()));
                    }
                    let line = cell.get(line_index);
                    let used = line.map_or(0, measured).min(widths[column]);
                    let padding = widths[column].saturating_sub(used);
                    let alignment = table
                        .alignments
                        .get(column)
                        .copied()
                        .unwrap_or(Alignment::None);
                    let (lead, trail) = match alignment {
                        Alignment::Right => (padding, 0),
                        Alignment::Center => (padding / 2, padding - padding / 2),
                        Alignment::None | Alignment::Left => (0, padding),
                    };
                    if lead > 0 {
                        spans.push(Span::raw(" ".repeat(lead)));
                    }
                    if let Some(line) = line {
                        spans.extend(line.spans.clone());
                    }
                    if trail > 0 {
                        spans.push(Span::raw(" ".repeat(trail)));
                    }
                    if !side_pad.is_empty() {
                        spans.push(Span::raw(side_pad.clone()));
                    }
                    spans.push(Span::styled(v, border_style));
                }
                lines.push(clip_line(Line::from(spans), block_width, self.theme));
            }
            if index + 1 < rendered_rows.len() && *header && index + 1 == table.header_rows {
                lines.push(border_line(ml, mm, mr));
            }
        }
        lines.push(border_line(bl, bm, br));
        let lines = self.wrap_fixed_block(lines);
        self.raw.push(Raw::Fixed(lines));
    }

    fn finish(self) -> Vec<Line<'static>> {
        let prose = self.prose_width;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut gap = true;
        let mut kept = 0;
        for raw in self.raw {
            let fixed = matches!(raw, Raw::Fixed(_));
            let produced = match raw {
                Raw::Wrap { lead, hang, spans } => hanging(lead, hang, &spans, prose),
                Raw::Fixed(lines) => lines,
                Raw::Blank => vec![Line::default()],
                Raw::Rule => vec![Line::from(Span::styled(
                    self.theme.rule(prose),
                    self.theme.style(Role::Faint),
                ))],
                Raw::Heading { spans, heavy } => heading(spans, heavy, prose, self.theme),
                Raw::CalloutTop(callout) => vec![callout_top(callout, prose, self.theme)],
                Raw::CalloutGap(callout) => vec![Line::from(Span::styled(
                    self.theme.vertical(),
                    self.theme.style(callout.role),
                ))],
                Raw::CalloutBottom(callout) => {
                    let [_, _, corner, _] = self.theme.corners();
                    vec![Line::from(Span::styled(
                        format!("{corner}{}", self.theme.rule(prose.saturating_sub(1))),
                        self.theme.style(callout.role),
                    ))]
                }
            };
            for line in produced {
                if !fixed && blank(&line) {
                    if !gap {
                        gap = true;
                        lines.push(line);
                    }
                    continue;
                }
                gap = false;
                lines.push(line);
                kept = lines.len();
            }
        }
        lines.truncate(kept);
        lines
    }
}

fn panel(
    lines: Vec<Line<'static>>,
    language: Option<&str>,
    width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    let Some(color) = theme.style(Role::InlineCode).bg else {
        let bar = Span::styled(format!("{} ", theme.vertical()), theme.style(Role::Faint));
        if lines.is_empty() {
            return vec![clip_line(Line::from(bar), width, theme)];
        }
        return lines
            .into_iter()
            .map(|line| {
                let mut spans = vec![bar.clone()];
                spans.extend(line.spans);
                clip_line(Line::from(spans), width, theme)
            })
            .collect();
    };
    let total = usize::from(width);
    let longest = lines.iter().map(measured).max().unwrap_or(0);
    let inner = longest
        .max(usize::from(width.min(PROSE_WIDTH)).saturating_sub(2))
        .min(total.saturating_sub(2));
    let row = |spans: Vec<Span<'static>>| {
        let clipped = if inner == 0 {
            Vec::new()
        } else if spans
            .iter()
            .map(|span| measure(span.content.as_ref()))
            .sum::<usize>()
            > inner
        {
            clip_line(
                Line::from(spans),
                u16::try_from(inner).unwrap_or(u16::MAX),
                theme,
            )
            .spans
        } else {
            spans
        };
        let used: usize = clipped
            .iter()
            .map(|span| measure(span.content.as_ref()))
            .sum();
        let mut out = vec![Span::styled(" ", Style::default().bg(color))];
        out.extend(
            clipped
                .into_iter()
                .map(|span| Span::styled(span.content, span.style.bg(color))),
        );
        out.push(Span::styled(
            " ".repeat(inner.saturating_sub(used) + 1),
            Style::default().bg(color),
        ));
        clip_line(Line::from(out), width, theme)
    };
    let label = language
        .map(|lang| sanitise(lang.split_whitespace().next().unwrap_or_default()).replace('\t', " "))
        .filter(|lang| !lang.is_empty() && inner > 0);
    let mut out = Vec::with_capacity(lines.len() + usize::from(label.is_some()));
    if let Some(label) = label {
        let pad = inner.saturating_sub(measure(&label));
        out.push(row(vec![
            Span::raw(" ".repeat(pad)),
            Span::styled(label, theme.style(Role::Faint)),
        ]));
    }
    if lines.is_empty() {
        out.push(row(Vec::new()));
    } else {
        out.extend(lines.into_iter().map(|line| row(line.spans)));
    }
    out
}

fn callout_top(callout: Callout, width: u16, theme: Theme) -> Line<'static> {
    let [corner, _, _, _] = theme.corners();
    let style = theme.style(callout.role);
    let used = measure(corner) + 2 + measure(callout.label) + 1;
    let rest = u16::try_from(usize::from(width).saturating_sub(used)).unwrap_or(0);
    clip_line(
        Line::from(vec![
            Span::styled(format!("{corner}{} ", theme.rule(1)), style),
            Span::styled(callout.label, style.add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {}", theme.rule(rest)), style),
        ]),
        width,
        theme,
    )
}

fn hanging(
    lead: Vec<Span<'static>>,
    hang: Vec<Span<'static>>,
    spans: &[Span<'static>],
    width: u16,
) -> Vec<Line<'static>> {
    let indent: usize = hang.iter().map(|span| measure(span.content.as_ref())).sum();
    let body = u16::try_from(usize::from(width).saturating_sub(indent).max(1)).unwrap_or(width);
    let wrapped = wrap_spans(spans, body);
    if wrapped.is_empty() {
        return vec![Line::from(lead)];
    }
    let mut lead = Some(lead);
    wrapped
        .into_iter()
        .map(|line| {
            let mut out = lead.take().unwrap_or_else(|| hang.clone());
            out.extend(line.spans);
            Line::from(out)
        })
        .collect()
}

fn heading(spans: Vec<Span<'static>>, heavy: bool, width: u16, theme: Theme) -> Vec<Line<'static>> {
    let rule = |cells: usize| {
        let cells = u16::try_from(cells).unwrap_or(u16::MAX);
        let text = if heavy {
            theme.heavy_rule(cells)
        } else {
            theme.rule(cells)
        };
        Span::styled(text, theme.style(Role::Faint))
    };
    let total = usize::from(width);
    let title: usize = spans
        .iter()
        .map(|span| measure(span.content.as_ref()))
        .sum();
    if title + 4 <= total {
        let tail = total - title - 1;
        let mut line = spans;
        line.push(Span::raw(" "));
        line.push(rule(tail));
        return vec![Line::from(line)];
    }
    let mut lines = wrap_spans(&spans, width);
    lines.push(Line::from(rule(total)));
    lines
}

fn trim_cell_spans(spans: &mut Vec<Span<'static>>) {
    while let Some(first) = spans.first_mut() {
        let trimmed = first.content.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            spans.remove(0);
        } else {
            if trimmed.len() != first.content.len() {
                first.content = trimmed.to_owned().into();
            }
            break;
        }
    }
    while let Some(last) = spans.last_mut() {
        let trimmed = last.content.trim_end_matches([' ', '\t']);
        if trimmed.is_empty() {
            spans.pop();
        } else {
            if trimmed.len() != last.content.len() {
                last.content = trimmed.to_owned().into();
            }
            break;
        }
    }
}

fn cell_width(spans: &[Span<'static>]) -> usize {
    let mut best = 0usize;
    let mut current = 0usize;
    for span in spans {
        for (index, part) in span.content.split('\n').enumerate() {
            if index > 0 {
                best = best.max(current);
                current = 0;
            }
            current = current.saturating_add(measure(part));
        }
    }
    best.max(current)
}

fn wrap_cell_spans(
    spans: &[Span<'static>],
    width: usize,
    header: bool,
    total: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    let width = u16::try_from(width.max(1)).unwrap_or(total.max(1));
    let styled: Vec<Span<'static>> = if header {
        spans
            .iter()
            .map(|span| {
                Span::styled(
                    span.content.clone(),
                    span.style.add_modifier(Modifier::BOLD),
                )
            })
            .collect()
    } else {
        spans.to_vec()
    };
    let mut lines = wrap_spans(&styled, width);
    for line in &mut lines {
        *line = clip_line(std::mem::take(line), width, theme);
    }
    lines
}

fn is_html_break(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
        return false;
    };
    let inner = inner.trim().trim_end_matches('/').trim();
    inner.eq_ignore_ascii_case("br")
}

fn is_literal_angle_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
        return false;
    };
    if inner.is_empty() || inner.starts_with(['/', '!', '?']) {
        return false;
    }
    let tag = inner
        .split(|ch: char| ch.is_whitespace() || ch == '/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !matches!(
        tag.as_str(),
        "a" | "abbr"
            | "article"
            | "aside"
            | "b"
            | "blockquote"
            | "br"
            | "code"
            | "dd"
            | "del"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "figcaption"
            | "figure"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "i"
            | "img"
            | "input"
            | "ins"
            | "kbd"
            | "li"
            | "main"
            | "mark"
            | "nav"
            | "ol"
            | "p"
            | "picture"
            | "pre"
            | "q"
            | "rp"
            | "rt"
            | "ruby"
            | "s"
            | "samp"
            | "section"
            | "small"
            | "source"
            | "span"
            | "strong"
            | "style"
            | "sub"
            | "summary"
            | "sup"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "u"
            | "ul"
            | "var"
    )
}

#[cfg(test)]
mod tests {
    use super::render;
    use crate::link;
    use crate::theme::{ColorTier, GlyphTier, Role, Theme};

    fn text(markdown: &str, theme: Theme, width: usize) -> Vec<String> {
        render(markdown, theme, width)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn renders_headings_strong_inline_code_lists_tasks_and_code() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks);
        let md = "# Top\n\n## Sub\n\nSome **bold** and `code`.\n\n- [x] done\n- [ ] todo\n\n```rust\nfn x() {}\n```";
        let lines = render(md, theme, 30);
        let plain: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert!(plain[0].starts_with("Top ━━━"), "{plain:?}");
        assert!(plain[2].starts_with("Sub ───"), "{plain:?}");
        assert!(plain.iter().any(|l| l == "☑ done"), "{plain:?}");
        assert!(plain.iter().any(|l| l == "☐ todo"), "{plain:?}");
        assert!(plain.iter().any(|l| l == "│ fn x() {}"), "{plain:?}");
        assert!(
            lines[4]
                .spans
                .iter()
                .any(|s| s.content == "bold" && s.style.fg == theme.fg(Role::ProseStrong))
        );
        assert!(
            lines[4]
                .spans
                .iter()
                .any(|s| s.content == "code" && s.style.fg == theme.fg(Role::InlineCode))
        );
    }

    #[test]
    fn renders_gfm_tables_callouts_and_osc8_links() {
        let theme = Theme::new(ColorTier::TrueColor, GlyphTier::Blocks).with_links(true);
        let table = text("| a | b |\n|---|---|\n| 1 | 2 |", theme, 40);
        assert!(table[0].starts_with('╭'), "{table:?}");
        assert!(
            table.last().is_some_and(|l| l.starts_with('╰')),
            "{table:?}"
        );

        let callout = text("> [!WARNING]\n> Watch out", theme, 30);
        assert!(callout[0].starts_with("╭─ warning"), "{callout:?}");
        assert!(
            callout.iter().any(|l| l.contains("Watch out")),
            "{callout:?}"
        );
        assert!(
            callout.last().is_some_and(|l| l.starts_with('╰')),
            "{callout:?}"
        );

        let linked = render("[site](https://x.dev/docs)", theme, 40);
        assert!(
            linked[0].spans.iter().any(|s| link::marked(&s.content)),
            "{linked:?}"
        );
        assert!(linked[0].to_string().contains("(x.dev)"), "{linked:?}");
    }

    #[test]
    fn ascii_tier_emits_no_unicode_in_tables_headings_or_tasks() {
        let theme = Theme::new(ColorTier::Ansi16, GlyphTier::Ascii);
        let md = "# Title\n\n## Sub\n\n- [x] done\n- [ ] todo\n\n| k | v |\n|---|---|\n| a | b |\n\n> [!NOTE]\n> hello -- world...";
        let joined = text(md, theme, 40).join("\n");
        assert!(joined.is_ascii(), "{joined}");
    }
}
