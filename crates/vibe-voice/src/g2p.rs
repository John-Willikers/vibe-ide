//! English text to Kokoro phonemes, from the lexicons sherpa-onnx ships
//! with Kokoro v1.0 (misaki's dictionaries, one phoneme per codepoint).
//!
//! sherpa-onnx 2.x reads Kokoro's text through those lexicons only (no
//! espeak-ng) and *skips* any word it doesn't find: "wants", "wanted",
//! "Godot" and every number vanish from what is said. So Jarvis does the
//! lookup itself and hands sherpa-onnx the phonemes
//! ([`crate::tts::OfflineTts::generate_phonemes`]), with what misaki does
//! for words a dictionary lacks:
//!
//! - the plural / third-person `-s`, past `-ed` and `-ing` of a known
//!   stem (misaki's rules: `s`/`z`/`ᵻz`, `t`/`d`/`ᵻd`, flapped `ɾɪŋ`);
//! - `'s`, `'ll`, `'re`, `'ve`, `'d` on a known word;
//! - acronyms (`PR`, `CI`, `GPU`) spelled out;
//! - hyphenated and run-together words (`GitHub` = `git` + `hub`) split
//!   into known pieces, with letter sounds for what no piece covers;
//! - digits read one by one (the caller spells numbers out first);
//! - `the` as `ðə` before a consonant and `ði` before a vowel, `a` as `ɐ`.

use std::collections::HashMap;
use std::path::Path;

use crate::error::{Result, VoiceError};

/// Marks passed through to Kokoro (it has tokens for them).
const PUNCTUATION: &str = ";:,.!?—…\"()“”";

/// Words Kokoro's lexicons lack (or get wrong) that Jarvis says a lot,
/// in misaki's US phonemes.
const EXTRA: &[(&str, &str)] = &[
    ("jarvis", "ʤˈɑɹvɪs"),
    ("godot", "ɡədˈO"),
    ("github", "ɡˈɪthˌʌb"),
    ("gitlab", "ɡˈɪtlˌæb"),
    ("repo", "ɹˈipO"),
    ("repos", "ɹˈipOz"),
    ("elevenlabs", "əlˈɛvənlˌæbz"),
    ("vibed", "vˈIbdˌi"),
    ("ntfy", "nˈOtəfˌI"),
    ("todo", "tˈudˌu"),
    ("todos", "tˈudˌuz"),
    ("cher", "ʃˈɛɹ"),
    ("y'all", "jˈɔl"),
    ("yall", "jˈɔl"),
];

/// All-caps words read as words, not spelled out.
const CAPS_WORDS: &[&str] = &[
    "A", "I", "OK", "AM", "AN", "AS", "AT", "BE", "BY", "DO", "GO", "HE", "IF", "IN", "IS", "IT",
    "ME", "MY", "NO", "OF", "ON", "OR", "SO", "TO", "UP", "US", "WE", "THE", "AND", "BUT", "FOR",
    "NOT", "YOU", "ALL", "ARE", "CAN", "HAS", "NOW", "OUT", "WAS", "YES", "HEY", "YO", "WOW",
];

/// Vowels (and the like) a `t` flaps after, in US English (misaki's
/// `US_TAUS`).
const US_TAUS: &str = "AIOWYiuæɑəɛɪɹʊʌ";

/// Phoneme codepoints that start with a vowel sound (for `the`).
const VOWELS: &str = "AIOQWYaiuæɑɒɔəɛɜɪʊʌᵻ";

/// A word lexicon: spelling (lowercase) to phonemes.
#[derive(Debug, Clone)]
pub struct Lexicon {
    words: HashMap<String, String>,
    british: bool,
    /// The longest piece [`Self::compound`] tries (the longest word known,
    /// at most [`MAX_PIECE`]).
    max_piece: usize,
}

/// The longest known piece an unknown word is split into.
const MAX_PIECE: usize = 24;

/// Words longer than this (in characters) aren't said: a hash, a blob of
/// base64 or a long run of numerals nobody wants read out.
pub const MAX_WORD: usize = 40;

impl Lexicon {
    /// Read a lexicon file (`word p h o n e s` per line); `british` for
    /// the British one (its reduced vowel is `ɪ`, not `ᵻ`).
    pub fn load(path: &Path, british: bool) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| VoiceError::Config(format!("{}: {e}", path.display())))?;
        Ok(Self::parse(&text, british))
    }

    /// A lexicon from its text (see [`Self::load`]).
    pub fn parse(text: &str, british: bool) -> Self {
        let mut words = HashMap::with_capacity(text.len() / 32);
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(word) = parts.next() else {
                continue;
            };
            let phonemes: String = parts.collect();
            if phonemes.is_empty() {
                continue;
            }
            // The first entry of a word wins (as in sherpa-onnx).
            words.entry(word.to_lowercase()).or_insert(phonemes);
        }
        for (w, p) in EXTRA {
            let p = if british {
                p.replace('O', "Q")
            } else {
                p.to_string()
            };
            words.insert(w.to_string(), p);
        }
        let max_piece = words
            .keys()
            .map(|k| k.chars().count())
            .max()
            .unwrap_or(1)
            .min(MAX_PIECE);
        Self {
            words,
            british,
            max_piece,
        }
    }

    /// How many words it knows.
    pub fn len(&self) -> usize {
        self.words.len()
    }

    /// Whether it knows none.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    fn known(&self, w: &str) -> Option<&str> {
        self.words.get(w).map(String::as_str)
    }

    /// `text` (one sentence or a few) as Kokoro phonemes: words separated
    /// by spaces, punctuation kept.
    pub fn phonemize(&self, text: &str) -> String {
        let tokens = tokenize(text);
        let mut out = String::with_capacity(text.len() * 2);
        for (i, t) in tokens.iter().enumerate() {
            match t {
                Token::Punct(c) => {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push(*c);
                    out.push(' ');
                }
                Token::Word(w) => {
                    let p = if w.eq_ignore_ascii_case("the") {
                        let next = tokens[i + 1..].iter().find_map(|t| match t {
                            Token::Word(w) => Some(self.word(w)),
                            Token::Punct(_) => None,
                        });
                        let before_vowel = next
                            .as_deref()
                            .and_then(|p| p.chars().find(|c| !matches!(c, 'ˈ' | 'ˌ')))
                            .is_some_and(|c| VOWELS.contains(c));
                        if before_vowel { "ði" } else { "ðə" }.to_string()
                    } else {
                        self.word(w)
                    };
                    if p.is_empty() {
                        continue;
                    }
                    out.push_str(&p);
                    out.push(' ');
                }
            }
        }
        out.trim_end().to_string()
    }

    /// One word's phonemes (letters, digits and apostrophes; any case).
    /// Nothing for a word over [`MAX_WORD`] characters.
    pub fn word(&self, word: &str) -> String {
        if word.chars().nth(MAX_WORD).is_some() {
            return String::new();
        }
        if word.chars().all(|c| c.is_ascii_digit()) {
            return word
                .chars()
                .filter_map(|d| self.known(DIGITS[d as usize - '0' as usize]))
                .collect::<Vec<_>>()
                .join(" ");
        }
        let lower = word.to_lowercase();
        if lower == "a" {
            return "ɐ".into();
        }
        // An acronym, maybe with a plural `s` (PRs).
        let core = word
            .strip_suffix('s')
            .filter(|c| c.chars().count() >= 2 && is_caps(c))
            .unwrap_or(word);
        let letters = core.chars().filter(|c| c.is_alphabetic()).count();
        let caps = letters >= 2 && is_caps(core);
        if caps && letters <= 5 && !CAPS_WORDS.contains(&word) {
            return self.spell(word);
        }
        if let Some(p) = self.known(&lower) {
            return p.to_string();
        }
        if let Some(p) = self.inflected(&lower) {
            return p;
        }
        if caps && !lower.contains('\'') && letters <= 7 {
            return self.spell(word);
        }
        // camelCase and hyphens: piece by piece.
        let pieces = split_case(word);
        if pieces.len() > 1 {
            return join_pieces(pieces.iter().map(|p| self.word(p)));
        }
        let bare: String = lower.chars().filter(|c| c.is_alphabetic()).collect();
        if bare.is_empty() {
            return String::new();
        }
        if let Some(p) = self.known(&bare) {
            return p.to_string();
        }
        self.compound(&bare)
    }

    /// A known word with an ending the lexicon lacks.
    fn inflected(&self, w: &str) -> Option<String> {
        let n = w.len();
        if !w.is_ascii() {
            return None;
        }
        // Contractions on a known word.
        for (end, add) in [
            ("'s", ""),
            ("'ll", "l"),
            ("'re", "ɹ"),
            ("'ve", "v"),
            ("'d", "d"),
        ] {
            if let Some(stem) = w.strip_suffix(end)
                && let Some(p) = self
                    .known(stem)
                    .map(str::to_string)
                    .or_else(|| self.inflected(stem))
            {
                return Some(if end == "'s" { self.s(&p) } else { p + add });
            }
        }
        if let Some(stem) = w.strip_suffix("s'")
            && let Some(p) = self.known(stem)
        {
            return Some(self.s(p));
        }
        let known = |s: &str| self.known(s).map(str::to_string);
        if n >= 3 && w.ends_with('s') {
            if !w.ends_with("ss")
                && let Some(p) = known(&w[..n - 1])
            {
                return Some(self.s(&p));
            }
            if n > 4
                && w.ends_with("es")
                && !w.ends_with("ies")
                && let Some(p) = known(&w[..n - 2])
            {
                return Some(self.s(&p));
            }
            if n > 4
                && w.ends_with("ies")
                && let Some(p) = known(&format!("{}y", &w[..n - 3]))
            {
                return Some(self.s(&p));
            }
        }
        if n >= 4 && w.ends_with('d') {
            if !w.ends_with("dd")
                && let Some(p) = known(&w[..n - 1])
            {
                return Some(self.ed(&p));
            }
            if n > 4 && w.ends_with("ed") && !w.ends_with("eed") {
                if let Some(p) = known(&w[..n - 2]) {
                    return Some(self.ed(&p));
                }
                if w.ends_with("ied")
                    && let Some(p) = known(&format!("{}y", &w[..n - 3]))
                {
                    return Some(self.ed(&p));
                }
                // stopped: stop
                let b = w.as_bytes();
                if n > 5
                    && b[n - 3] == b[n - 4]
                    && let Some(p) = known(&w[..n - 3])
                {
                    return Some(self.ed(&p));
                }
            }
        }
        if n >= 5 && w.ends_with("ing") {
            let stem = &w[..n - 3];
            if n > 5
                && let Some(p) = known(stem)
            {
                return Some(self.ing(&p));
            }
            if let Some(p) = known(&format!("{stem}e")) {
                return Some(self.ing(&p));
            }
            let b = w.as_bytes();
            if n > 5
                && (b[n - 4] == b[n - 5] || w.ends_with("cking"))
                && let Some(p) = known(&w[..n - 4])
            {
                return Some(self.ing(&p));
            }
        }
        for (end, add) in [("ly", "li"), ("ness", "nəs"), ("er", "əɹ"), ("ers", "əɹz")] {
            if n > end.len() + 2
                && let Some(stem) = w.strip_suffix(end)
                && let Some(p) = known(stem)
            {
                let add = if self.british && end.starts_with("er") {
                    add.replace('ɹ', "")
                } else {
                    add.to_string()
                };
                return Some(p + &add);
            }
        }
        None
    }

    fn reduced(&self) -> char {
        if self.british { 'ɪ' } else { 'ᵻ' }
    }

    /// misaki's `-s`.
    fn s(&self, stem: &str) -> String {
        match stem.chars().last() {
            Some(c) if "ptkfθ".contains(c) => format!("{stem}s"),
            Some(c) if "szʃʒʧʤ".contains(c) => format!("{stem}{}z", self.reduced()),
            _ => format!("{stem}z"),
        }
    }

    /// misaki's `-ed`.
    fn ed(&self, stem: &str) -> String {
        let mut cs = stem.chars().rev();
        let last = cs.next();
        let before = cs.next();
        match last {
            Some(c) if "pkfθʃsʧ".contains(c) => format!("{stem}t"),
            Some('d') => format!("{stem}{}d", self.reduced()),
            Some('t') if !self.british && before.is_some_and(|b| US_TAUS.contains(b)) => {
                format!("{}ɾᵻd", &stem[..stem.len() - 1])
            }
            Some('t') if self.british => format!("{stem}ɪd"),
            Some('t') => format!("{stem}ᵻd"),
            _ => format!("{stem}d"),
        }
    }

    /// misaki's `-ing`.
    fn ing(&self, stem: &str) -> String {
        let mut cs = stem.chars().rev();
        let last = cs.next();
        let before = cs.next();
        if !self.british && last == Some('t') && before.is_some_and(|b| US_TAUS.contains(b)) {
            return format!("{}ɾɪŋ", &stem[..stem.len() - 1]);
        }
        format!("{stem}ɪŋ")
    }

    /// Letter names, one stress at the end: `PR` = `pˌiˈɑɹ`.
    fn spell(&self, word: &str) -> String {
        let names: Vec<String> = word
            .chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| {
                if let Some(d) = c.to_digit(10) {
                    return self
                        .known(DIGITS[d as usize])
                        .unwrap_or_default()
                        .to_string();
                }
                let l = c.to_ascii_lowercase();
                if l == 's' && c == 's' {
                    // The plural of an acronym.
                    return "z".to_string();
                }
                letter_name(l, self.british).to_string()
            })
            .collect();
        // The stress on the last letter: "pee-AR".
        let last = names.iter().rposition(|n| n.contains('ˈ')).unwrap_or(0);
        names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                if i == last {
                    n.clone()
                } else {
                    n.replace('ˈ', "ˌ")
                }
            })
            .collect()
    }

    /// An unknown word, split into the fewest known pieces (at least two
    /// letters each), letter sounds filling what none covers.
    fn compound(&self, w: &str) -> String {
        let chars: Vec<char> = w.chars().collect();
        let n = chars.len();
        // best[j]: the cheapest cover of chars[..j] as (cost, where its
        // last piece starts, that piece's phonemes); rebuilt at the end.
        // Pieces are at most `max_piece` long: linear in the word.
        let mut best: Vec<Option<(u32, usize, &str)>> = vec![None; n + 1];
        best[0] = Some((0, 0, ""));
        let mut piece = String::new();
        for i in 0..n {
            let Some((cost, _, _)) = best[i] else {
                continue;
            };
            // A letter's sound: always possible, the dearest.
            if best[i + 1].is_none_or(|(b, _, _)| cost + 5 < b) {
                best[i + 1] = Some((cost + 5, i, letter_sound(chars[i])));
            }
            piece.clear();
            piece.push(chars[i]);
            for j in i + 2..=n.min(i + self.max_piece) {
                piece.push(chars[j - 1]);
                if let Some(p) = self.words.get(&piece) {
                    // Short pieces are a worse guess than long ones.
                    let total = cost + if j - i == 2 { 4 } else { 3 };
                    if best[j].is_none_or(|(b, _, _)| total < b) {
                        best[j] = Some((total, i, p.as_str()));
                    }
                }
            }
        }
        let mut pieces = Vec::new();
        let mut j = n;
        while j > 0 {
            let Some((_, i, p)) = best[j] else {
                return String::new();
            };
            pieces.push(p.to_string());
            j = i;
        }
        pieces.reverse();
        join_pieces(pieces.into_iter())
    }
}

const DIGITS: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];

/// Pieces of one word as one: a single primary stress (the first piece's;
/// the others' become secondary).
fn join_pieces(pieces: impl Iterator<Item = String>) -> String {
    let mut out = String::new();
    let mut stressed = false;
    for p in pieces {
        for c in p.chars() {
            if c == 'ˈ' {
                out.push(if stressed { 'ˌ' } else { 'ˈ' });
                stressed = true;
            } else {
                out.push(c);
            }
        }
    }
    out
}

fn letter_name(c: char, british: bool) -> &'static str {
    match c {
        'a' => "ˈA",
        'b' => "bˈi",
        'c' => "sˈi",
        'd' => "dˈi",
        'e' => "ˈi",
        'f' => "ˈɛf",
        'g' => "ʤˈi",
        'h' => "ˈAʧ",
        'i' => "ˈI",
        'j' => "ʤˈA",
        'k' => "kˈA",
        'l' => "ˈɛl",
        'm' => "ˈɛm",
        'n' => "ˈɛn",
        'o' if british => "ˈQ",
        'o' => "ˈO",
        'p' => "pˈi",
        'q' => "kjˈu",
        'r' if british => "ˈɑː",
        'r' => "ˈɑɹ",
        's' => "ˈɛs",
        't' => "tˈi",
        'u' => "jˈu",
        'v' => "vˈi",
        'w' => "dˈʌbəljˌu",
        'x' => "ˈɛks",
        'y' => "wˈI",
        'z' if british => "zˈɛd",
        'z' => "zˈi",
        _ => "",
    }
}

fn letter_sound(c: char) -> &'static str {
    match c {
        'a' => "æ",
        'b' => "b",
        'c' | 'k' | 'q' => "k",
        'd' => "d",
        'e' => "ɛ",
        'f' => "f",
        'g' => "ɡ",
        'h' => "h",
        'i' => "ɪ",
        'j' => "ʤ",
        'l' => "l",
        'm' => "m",
        'n' => "n",
        'o' => "ɑ",
        'p' => "p",
        'r' => "ɹ",
        's' => "s",
        't' => "t",
        'u' => "ʌ",
        'v' => "v",
        'w' => "w",
        'x' => "ks",
        'y' => "i",
        'z' => "z",
        _ => "",
    }
}

/// All its letters are capitals.
fn is_caps(w: &str) -> bool {
    w.chars().all(|c| c.is_uppercase() || !c.is_alphabetic())
}

/// `GitHub` → `Git`, `Hub`; `well-known` → `well`, `known`.
fn split_case(word: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = word.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '-' || c == '_' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1);
        let boundary = !cur.is_empty()
            && ((c.is_uppercase() && prev.is_some_and(|p| p.is_lowercase()))
                // `HTTPServer`: the `S` starts a word.
                || (c.is_uppercase()
                    && prev.is_some_and(|p| p.is_uppercase())
                    && next.is_some_and(|n| n.is_lowercase()))
                || (c.is_ascii_digit() != prev.is_some_and(|p| p.is_ascii_digit())));
        if boundary {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Punct(char),
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<Token>| {
        let w = cur.trim_matches(|c| c == '\'' || c == '’' || c == '-' || c == '_');
        if !w.is_empty() {
            out.push(Token::Word(w.to_string()));
        }
        cur.clear();
    };
    for c in text.chars() {
        let c = if c == '’' { '\'' } else { c };
        if c.is_alphanumeric() || c == '\'' || c == '-' || c == '_' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
            if PUNCTUATION.contains(c) {
                out.push(Token::Punct(c));
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEX: &str = "\
want w ˈ ɑ n t
use j ˈ u z
box b ˈ ɑ k s
try t ɹ ˈ I
stop s t ˈ ɑ p
make m ˈ A k
run ɹ ˈ ʌ n
boss b ˈ ɔ s
sessions s ˈ ɛ ʃ ə n z
the ð i
a A
git ɡ ˈ ɪ t
hub h ˈ ʌ b
two t ˈ u
one w ˈ ʌ n
zero z ˈ ɪ ɹ O
apple ˈ æ p ə l
need n ˈ i d
well w ˈ ɛ l
known n ˈ O n
it ɪ t
wait w ˈ A t
";

    fn lex() -> Lexicon {
        Lexicon::parse(LEX, false)
    }

    #[test]
    fn known_words_and_punctuation() {
        assert_eq!(lex().phonemize("Boss, two sessions."), "bˈɔs, tˈu sˈɛʃənz.");
        assert_eq!(lex().phonemize("  boss  !  "), "bˈɔs!");
    }

    #[test]
    fn endings_the_lexicon_lacks() {
        let l = lex();
        assert_eq!(l.word("wants"), "wˈɑnts");
        assert_eq!(l.word("wanted"), "wˈɑntᵻd");
        assert_eq!(l.word("used"), "jˈuzd");
        assert_eq!(l.word("boxes"), "bˈɑksᵻz");
        assert_eq!(l.word("tries"), "tɹˈIz");
        assert_eq!(l.word("stopped"), "stˈɑpt");
        assert_eq!(l.word("needed"), "nˈidᵻd");
        assert_eq!(l.word("making"), "mˈAkɪŋ");
        assert_eq!(l.word("running"), "ɹˈʌnɪŋ");
        assert_eq!(l.word("waiting"), "wˈAɾɪŋ");
        assert_eq!(l.word("boss's"), "bˈɔsᵻz");
        assert_eq!(l.word("Git's"), "ɡˈɪts");
        assert_eq!(l.word("it'll"), "ɪtl");
        // British: ɪ, not ᵻ, and no flap.
        let gb = Lexicon::parse(LEX, true);
        assert_eq!(gb.word("wanted"), "wˈɑntɪd");
        assert_eq!(gb.word("boxes"), "bˈɑksɪz");
    }

    #[test]
    fn the_and_a() {
        let l = lex();
        assert_eq!(l.phonemize("the boss"), "ðə bˈɔs");
        assert_eq!(l.phonemize("the apple"), "ði ˈæpəl");
        assert_eq!(l.phonemize("a boss"), "ɐ bˈɔs");
    }

    #[test]
    fn acronyms_are_spelled() {
        let l = lex();
        assert_eq!(l.word("PR"), "pˌiˈɑɹ");
        assert_eq!(l.word("PRs"), "pˌiˈɑɹz");
        assert_eq!(l.word("CI"), "sˌiˈI");
        // Shouted words aren't.
        assert_eq!(l.word("IT"), "ɪt");
    }

    #[test]
    fn unknown_words_are_pieced_together() {
        let l = lex();
        // Split by case, by hyphen, or by known pieces.
        assert_eq!(l.word("GitHub"), "ɡˈɪthˌʌb");
        assert_eq!(l.word("GitHat"), "ɡˈɪthæt");
        assert_eq!(l.word("well-known"), "wˈɛlnˌOn");
        assert_eq!(l.word("githubs"), "ɡˈɪthˌʌbz");
        assert_eq!(l.word("wellknown"), "wˈɛlnˌOn");
        // Nothing known at all: letter sounds, never silence.
        assert_eq!(l.word("zq"), "zk");
        // Extra words Jarvis says.
        assert_eq!(l.word("Jarvis"), "ʤˈɑɹvɪs");
        assert_eq!(l.word("Godot's"), "ɡədˈOz");
    }

    #[test]
    fn digits_one_by_one() {
        assert_eq!(lex().word("210"), "tˈu wˈʌn zˈɪɹO");
    }

    #[test]
    fn odd_input_never_panics() {
        let l = lex();
        for t in [
            "",
            "   \n\t ",
            "'",
            "-",
            "_",
            "--'_'--",
            "ǅ",
            "٣",
            "日本語",
            "🎉🎉",
            "\u{0}",
        ] {
            assert_eq!(l.phonemize(t), "", "{t:?}");
            assert_eq!(l.word(t), "", "{t:?}");
        }
        // Punctuation alone is kept (Kokoro has tokens for it).
        assert_eq!(l.phonemize("?!…"), "?!…");
        // Accented letters: the plain ones still get sounds.
        assert_eq!(l.word("café"), "kæf");
        assert!(!l.word("İstanbul").is_empty());
        assert!(!l.phonemize("İstanbul, café!").is_empty());
        // Mixed case, marks and numerals in one word.
        let w = l.word("aB-Cd_9x'");
        assert!(!w.is_empty());
        assert!(!l.phonemize("aB-Cd_9x'").is_empty());
    }

    #[test]
    fn long_words_are_skipped_quickly() {
        let l = lex();
        let start = std::time::Instant::now();
        let digits = "1234567890".repeat(400);
        assert_eq!(l.word(&digits), "");
        assert_eq!(l.phonemize(&format!("boss {digits} boss")), "bˈɔs bˈɔs");
        let letters = "gitwellknownhub".repeat(700);
        assert!(letters.len() > 10_000);
        assert_eq!(l.word(&letters), "");
        assert_eq!(l.phonemize(&letters), "");
        // Just under the cap: split into pieces, still fast.
        let under = "githubwellknownapple".repeat(2);
        assert_eq!(under.chars().count(), MAX_WORD);
        assert!(!l.word(&under).is_empty());
        // The splitter itself is linear, whatever reaches it.
        let pieces = l.compound(&"wellgit".repeat(3_000));
        assert!(pieces.starts_with("wˈɛlɡˌɪt"), "{}", &pieces[..40]);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn splitting_by_case() {
        assert_eq!(split_case("GitHub"), ["Git", "Hub"]);
        assert_eq!(split_case("HTTPServer"), ["HTTP", "Server"]);
        assert_eq!(split_case("well-known"), ["well", "known"]);
        assert_eq!(split_case("v2"), ["v", "2"]);
        assert_eq!(split_case("boss"), ["boss"]);
    }
}
