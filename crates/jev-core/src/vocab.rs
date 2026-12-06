use std::collections::HashSet;

use crate::pattern::Pattern;

pub const STRING_PIECE_LIMIT: usize = 240;

const MAX_ENRICHMENT: usize = 160;
const SEPARATOR_PIECES: [&str; 12] = [
    ", ", ": ", "! ", "? ", ". ", "\n", ",", ":", "!", "?", ".", " ",
];
const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_";

static WORD: Pattern = Pattern::new(r"[A-Za-z_][A-Za-z_0-9]*");
static IDENTIFIER: Pattern = Pattern::new(r"^[a-z_][a-z_0-9]*$");
static QUOTED: Pattern = Pattern::new(r#"`([^`\n]+)`|"([^"\n]+)"|'([^'\n]+)'"#);
static NUMBER: Pattern = Pattern::new(r"-?\d+(?:\.\d+)?");

fn unique<I: IntoIterator<Item = String>>(items: I, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .take(limit)
        .collect()
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[must_use]
pub fn objective_words(objective: &str) -> Vec<String> {
    WORD.find_all(objective)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[must_use]
pub fn identifier_candidates(
    words: &[String],
    keywords: &HashSet<String>,
    seeds: &[String],
) -> Vec<String> {
    let filtered = words
        .iter()
        .filter(|word| IDENTIFIER.is_match(word) && !keywords.contains(*word))
        .cloned();
    unique(filtered.chain(seeds.iter().cloned()), 180)
}

#[must_use]
pub fn quoted_literals(objective: &str) -> Vec<String> {
    QUOTED
        .first_group(objective)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[must_use]
pub fn phrase_literals(words: &[String]) -> Vec<String> {
    let mut literals = Vec::new();
    for start in 0..words.len() {
        for count in 1..=3 {
            if start + count > words.len() {
                break;
            }
            let phrase = words[start..start + count].join(" ");
            let capital = capitalize(&phrase);
            literals.push(phrase);
            literals.push(capital.clone());
            literals.push(format!("{capital}!"));
            if count > 1 {
                let rest = words[start + 1..start + count].join(" ");
                literals.push(format!("{}, {rest}!", capitalize(&words[start])));
            }
        }
    }
    literals
}

#[must_use]
pub fn string_candidates(literals: &[String]) -> Vec<String> {
    unique(literals.iter().cloned(), 220)
}

#[must_use]
pub fn string_pieces(objective: &str, words: &[String], identifiers: &[String]) -> Vec<String> {
    let enrichment = unique(
        quoted_literals(objective)
            .into_iter()
            .chain(phrase_literals(words))
            .chain(identifiers.iter().cloned())
            .chain(words.iter().cloned()),
        MAX_ENRICHMENT,
    );
    let fixed = SEPARATOR_PIECES
        .iter()
        .map(|piece| (*piece).to_owned())
        .chain(ALPHABET.chars().map(String::from));
    unique(enrichment.into_iter().chain(fixed), STRING_PIECE_LIMIT)
}

#[must_use]
pub fn string_token_pieces(result: &str, pieces: &[String], candidates: &[String]) -> Vec<String> {
    let limit = 24.min(STRING_PIECE_LIMIT.saturating_sub(pieces.len()));
    let extends = |piece: &String| piece.len() > result.len() && piece.starts_with(result);
    let mut continuations = if result.is_empty() || limit == 0 {
        Vec::new()
    } else {
        unique(
            candidates
                .iter()
                .filter(|candidate| extends(candidate))
                .map(|candidate| candidate[result.len()..].to_owned()),
            usize::MAX,
        )
    };
    continuations.sort_by_key(|piece| std::cmp::Reverse(utf16_len(piece)));
    continuations.truncate(limit);
    let base = pieces
        .iter()
        .filter(|piece| result.is_empty() || !extends(piece))
        .cloned();
    unique(continuations.into_iter().chain(base), usize::MAX)
}

#[must_use]
pub fn number_candidates(objective: &str) -> Vec<f64> {
    let defaults = [
        0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 20.0, 50.0, 100.0, 1000.0, -1.0,
    ];
    let found = NUMBER
        .find_all(objective)
        .into_iter()
        .filter_map(|text| text.parse::<f64>().ok());
    let mut numbers: Vec<f64> = Vec::new();
    for number in defaults.into_iter().chain(found) {
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    numbers.retain(|number| number.is_finite());
    numbers.truncate(200);
    numbers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn words_identifiers_and_quotes_come_from_the_objective() {
        let objective = "print `hello world` and \"Bye\" then 'x' for Count_1";
        let words = objective_words(objective);
        assert_eq!(
            words,
            strings(&[
                "print", "hello", "world", "and", "Bye", "then", "x", "for", "Count_1"
            ])
        );
        let keywords = HashSet::from(["for".to_owned()]);
        assert_eq!(
            identifier_candidates(&words, &keywords, &strings(&["seed", "print"])),
            strings(&["print", "hello", "world", "and", "then", "x", "seed"])
        );
        assert_eq!(
            quoted_literals(objective),
            strings(&["hello world", "Bye", "x"])
        );
    }

    #[test]
    fn phrases_expand_to_capitalized_and_greeting_forms() {
        assert_eq!(
            phrase_literals(&strings(&["hello", "world"])),
            strings(&[
                "hello",
                "Hello",
                "Hello!",
                "hello world",
                "Hello world",
                "Hello world!",
                "Hello, world!",
                "world",
                "World",
                "World!",
            ])
        );
    }

    #[test]
    fn string_pieces_keep_separators_and_alphabet_under_the_cap() {
        let words: Vec<String> = (0..200).map(|index| format!("w{index}")).collect();
        let pieces = string_pieces("", &words, &[]);
        assert_eq!(pieces.len(), 235);
        assert!(pieces.contains(&", ".to_owned()));
        assert!(pieces.contains(&"_".to_owned()));
        assert!(pieces.contains(&"Z".to_owned()));
    }

    #[test]
    fn token_pieces_offer_longest_continuations_first() {
        let pieces = strings(&["abc", "ab", "a", " "]);
        let candidates = strings(&["abc", "abcdef", "abx"]);
        assert_eq!(
            string_token_pieces("ab", &pieces, &candidates),
            strings(&["cdef", "c", "x", "ab", "a", " "])
        );
        assert_eq!(string_token_pieces("", &pieces, &candidates), pieces);
    }

    #[test]
    fn numbers_merge_defaults_with_objective_values() {
        let numbers = number_candidates("use 3, 2.5 and -7 or 1.0");
        assert_eq!(numbers.len(), 18);
        assert_eq!(numbers[16..], [2.5, -7.0]);
    }
}
