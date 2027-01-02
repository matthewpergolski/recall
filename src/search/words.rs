//! Word matching for search, in any alphabet.
//!
//! Every word of the query must be on the line, in any order and any case,
//! and each must match at the start of a word: `budget` finds "budgets" and
//! `art` does not find "start".

use super::fold::fold;

/// Punctuation around a typed word that is not part of it: `friday?` means
/// "friday". Signs such as `$`, `#` and `+` are kept.
const QUERY_EDGES: &str = ".,;:!?\"'()[]{}«»“”‘’";

/// A typed hyphen also finds the words written apart: "follow-up" is often
/// transcribed "follow up".
const HYPHENS: [char; 3] = ['-', '\u{2010}', '\u{2011}'];

pub struct Query {
    words: Vec<String>,
}

impl Query {
    /// None when the arguments hold no letter or digit to look for.
    pub fn new(args: &[String]) -> Option<Self> {
        let words: Vec<String> = args
            .iter()
            .flat_map(|arg| arg.split(|c: char| c.is_whitespace() || HYPHENS.contains(&c)))
            .map(|word| fold(word.trim_matches(|c| QUERY_EDGES.contains(c))))
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .collect();
        (!words.is_empty()).then_some(Self { words })
    }

    pub fn matches(&self, line: &str) -> bool {
        let line = fold(line);
        self.words.iter().all(|word| starts_a_word(&line, word))
    }
}

fn starts_a_word(line: &str, word: &str) -> bool {
    // A query such as `$5` begins with a sign, which starts no word.
    let begins_with_sign = !word.chars().next().is_some_and(is_word_char);
    let mut previous: Option<char> = None;
    line.char_indices().any(|(at, current)| {
        let boundary = begins_with_sign
            || previous.is_none_or(|c| !is_word_char(c) || is_unspaced(c))
            || is_unspaced(current);
        previous = Some(current);
        boundary && line[at..].starts_with(word)
    })
}

/// Marks that Unicode does not call alphabetic, such as a virama, are part of
/// their word, so outside ASCII only spaces and punctuation end one.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || (!c.is_ascii() && !c.is_whitespace() && !is_punctuation(c))
}

fn is_punctuation(c: char) -> bool {
    matches!(c,
        '\u{a1}'..='\u{bf}' | '×' | '÷'
        | '\u{60c}' | '\u{61b}' | '\u{61f}' | '\u{6d4}' | '\u{964}' | '\u{965}'
        | '\u{2010}'..='\u{206f}' | '\u{20a0}'..='\u{20cf}' | '\u{2190}'..='\u{2bff}'
        | '\u{3000}'..='\u{303f}' | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff01}'..='\u{ff0f}' | '\u{ff1a}'..='\u{ff20}'
        | '\u{ff3b}'..='\u{ff40}' | '\u{ff5b}'..='\u{ff65}'
        | '\u{1f000}'..='\u{1faff}')
}

/// Chinese and Japanese put no spaces between words, so any of their
/// characters can start one.
fn is_unspaced(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' | '\u{20000}'..='\u{3ffff}')
}

#[cfg(test)]
mod tests {
    use super::Query;

    fn query(words: &str) -> Query {
        Query::new(&[words.to_string()]).expect("a searchable query")
    }

    #[test]
    fn search_matches_the_start_of_a_word_only() {
        assert!(query("budget").matches("Two budgets are due."));
        assert!(query("art").matches("State of the art"));
        assert!(!query("art").matches("We start Friday"));
        assert!(query("off").matches("sign-off by Friday"));
    }

    #[test]
    fn search_needs_every_word_on_the_line_in_any_order_and_case() {
        let line = "We need the BUDGET signed off by Friday.";
        assert!(query("friday budget").matches(line));
        assert!(query("Budget, Friday?").matches(line));
        assert!(!query("budget monday").matches(line));
    }

    #[test]
    fn search_finds_words_in_other_alphabets() {
        assert!(query("josé").matches("Ask JOSÉ about it"));
        assert!(!query("os").matches("Ask José about it"));
        assert!(query("бюджет").matches("Нужен Бюджет к пятнице"));
        assert!(!query("юджет").matches("Нужен бюджет к пятнице"));
        assert!(query("οδοσ").matches("ΟΔΟΣ"));
        assert!(query("予算").matches("来年の予算を確認する"));
        assert!(query("budget").matches("予算budgetです"));
        // A virama is not alphabetic and must not split the word.
        assert!(query("नमस्ते").matches("नमस्ते दोस्तों"));
        assert!(!query("ते").matches("नमस्ते दोस्तों"));
    }

    #[test]
    fn search_treats_unicode_punctuation_as_a_word_break() {
        assert!(query("budget").matches("the «budget»—final"));
        assert!(query("final").matches("the «budget»—final"));
        assert!(query("don't").matches("We don’t ship"));
    }

    #[test]
    fn search_keeps_signs_that_belong_to_a_word() {
        assert!(query("$5").matches("it costs $5,000"));
        assert!(query("#launch").matches("see #launch"));
        assert!(!query("c++").matches("the call"));
    }

    #[test]
    fn search_rejects_a_query_with_nothing_to_look_for() {
        assert!(Query::new(&[]).is_none());
        assert!(Query::new(&["  ".to_string(), "?!".to_string()]).is_none());
    }

    #[test]
    fn search_reads_a_hyphen_in_the_query_as_a_space() {
        for typed in ["follow-up", "follow\u{2010}up", "follow\u{2011}up"] {
            assert!(query(typed).matches("Let's do a follow up"), "{typed}");
            assert!(query(typed).matches("Send the follow-up"), "{typed}");
            assert!(!query(typed).matches("We will follow"), "{typed}");
        }
    }

    #[test]
    fn search_ignores_latin_accents_in_both_stored_forms() {
        // One character for the accented letter, or a letter and then a mark.
        let (composed, decomposed) = ("Jos\u{e9}", "Jose\u{301}");
        for typed in ["jose", composed, decomposed] {
            for stored in ["Jose", composed, decomposed] {
                let line = format!("Ask {stored} today");
                assert!(query(typed).matches(&line), "{typed} in {line}");
            }
        }
        assert!(query("zoe francois soren lukasz").matches("Zoë, François, Søren, Łukasz"));
        assert!(query("istanbul").matches("İstanbul"));
        // Two marks on one letter.
        assert!(query("viet").matches("Vie\u{323}\u{302}t"));
    }

    #[test]
    fn search_keeps_the_marks_of_other_alphabets() {
        assert!(!query("\u{438}").matches("\u{439}"));
        assert!(!query("\u{43c}\u{43e}\u{438}").matches("\u{43c}\u{43e}\u{439}"));
        assert!(!query("\u{438}\u{306}").matches("\u{438}x"));
        assert!(!query("\u{304b}").matches("\u{304c}"));
    }

    #[test]
    fn search_matches_a_number_with_or_without_thousands_commas() {
        assert!(query("5000").matches("a budget of $5,000."));
        assert!(query("$5,000").matches("a budget of $5000"));
        assert!(query("1200000").matches("1,200,000 rows"));
        assert!(!query("000").matches("$5,000"));
        // Not thousands: the groups are not three digits.
        assert!(query("2026").matches("May 5,2026"));
        assert!(query("13").matches("items 12,13"));
    }
}
