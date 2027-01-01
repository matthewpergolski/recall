//! Rewrites text so that spellings a person means as the same compare equal.
//! Both the query and each line go through it; what is printed does not.

/// Accented lowercase Latin letters, by the plain letter each is typed as.
/// It covers the Latin-1 and Latin Extended-A letters, and `ș` and `ț`.
const ACCENTED: &[(char, &str)] = &[
    ('a', "àáâãäåāăą"),
    ('c', "çćĉċč"),
    ('d', "ďđ"),
    ('e', "èéêëēĕėęě"),
    ('g', "ĝğġģ"),
    ('h', "ĥħ"),
    ('i', "ìíîïĩīĭį"),
    ('j', "ĵ"),
    ('k', "ķ"),
    ('l', "ĺļľŀł"),
    ('n', "ñńņň"),
    ('o', "òóôõöøōŏő"),
    ('r', "ŕŗř"),
    ('s', "śŝşšș"),
    ('t', "ţťŧț"),
    ('u', "ùúûüũūŭůűų"),
    ('w', "ŵ"),
    ('y', "ýÿŷ"),
    ('z', "źżž"),
];

/// Lowercase, without Latin accents or thousands commas.
pub fn fold(text: &str) -> String {
    let lowercase = text.chars().flat_map(char::to_lowercase).map(|c| match c {
        'ς' => 'σ',
        '’' => '\'',
        other => other,
    });
    without_thousands_commas(without_latin_accents(lowercase))
}

/// An accented letter is stored as one character, or as the letter and then a
/// combining mark; both become the plain letter. Other alphabets keep their
/// marks, which make a different letter (`й` is not `и`).
fn without_latin_accents(lowercase: impl Iterator<Item = char>) -> String {
    let mut plain_text = String::new();
    let mut after_latin = false;
    for c in lowercase {
        if after_latin && ('\u{300}'..='\u{36f}').contains(&c) {
            continue;
        }
        // The range spares other alphabets a pass through the table.
        let plain = ('à'..='ț')
            .contains(&c)
            .then(|| ACCENTED.iter().find(|(_, forms)| forms.contains(c)))
            .flatten()
            .map_or(c, |&(plain, _)| plain);
        after_latin = plain.is_ascii_alphabetic();
        plain_text.push(plain);
    }
    plain_text
}

/// `5,000` is the number 5000: a comma between a digit and exactly three
/// digits is dropped.
fn without_thousands_commas(text: String) -> String {
    if !text.contains(',') {
        return text;
    }
    let chars: Vec<char> = text.chars().collect();
    let digit = |at: usize| chars.get(at).is_some_and(char::is_ascii_digit);
    let separates_thousands =
        |at: usize| at > 0 && digit(at - 1) && (1..=3).all(|n| digit(at + n)) && !digit(at + 4);
    chars
        .iter()
        .enumerate()
        .filter(|&(at, &c)| c != ',' || !separates_thousands(at))
        .map(|(_, &c)| c)
        .collect()
}
