use unicode_segmentation::UnicodeSegmentation;

const MARK: char = '\u{e007f}';
const TAG: u32 = 0xe0000;

pub(crate) fn clickable(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= 2048
        && url.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(crate) fn mark(text: &str, url: &str) -> String {
    let tag: String = std::iter::once(MARK)
        .chain(
            url.chars()
                .filter_map(|ch| char::from_u32(TAG + u32::from(ch))),
        )
        .collect();
    text.graphemes(true)
        .map(|grapheme| {
            let visible = grapheme.split(MARK).next().unwrap_or(grapheme);
            if visible.chars().all(char::is_whitespace) {
                return visible.to_owned();
            }
            format!("{visible}{tag}")
        })
        .collect()
}

pub(crate) fn marked(text: &str) -> bool {
    text.contains(MARK)
}

pub(crate) fn split(symbol: &str) -> (&str, Option<String>) {
    let Some(at) = symbol.find(MARK) else {
        return (symbol, None);
    };
    let url: String = symbol[at + MARK.len_utf8()..]
        .chars()
        .filter_map(|ch| char::from_u32(u32::from(ch).wrapping_sub(TAG)))
        .filter(char::is_ascii_graphic)
        .collect();
    let url = clickable(&url).then_some(url);
    (&symbol[..at], url)
}

pub(crate) fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::{clickable, host, mark, marked, split};
    use unicode_segmentation::UnicodeSegmentation;

    #[test]
    fn nested_mark_replaces_inner_url_instead_of_concatenating() {
        let inner = mark("badge", "https://img.example/a.png");
        let outer = mark(&inner, "https://doc.example/b");
        assert!(marked(&outer));
        for grapheme in outer.graphemes(true) {
            let (visible, url) = split(grapheme);
            assert_eq!(visible.len(), 1);
            assert_eq!(url.as_deref(), Some("https://doc.example/b"));
        }
    }

    #[test]
    fn clickable_and_host_handle_urls() {
        assert!(clickable("https://example.com/path?a=1"));
        assert!(!clickable("javascript:alert(1)"));
        assert!(!clickable("https://example.com/a b"));
        assert_eq!(host("https://docs.rs/ratatui/latest"), "docs.rs");
    }
}
