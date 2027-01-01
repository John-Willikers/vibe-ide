//! What the user's words mean before the brain hears them: the wake
//! phrase at the front of a transcript (the recognizer writes "hey
//! Jarvis" as "a jarvis", "page jarvis"...).

/// Words the recognizer writes for "Jarvis".
const JARVIS: [&str; 6] = ["jarvis", "jarvis's", "jervis", "jarvus", "javis", "jarvas"];

/// What the recognizer makes of "hey" / "yo" and the like.
const FILLER: [&str; 16] = [
    "a", "hey", "hay", "hi", "yo", "you", "your", "oh", "ok", "okay", "page", "eh", "uh", "um",
    "so", "the",
];

/// The words of `text`, lower case, without punctuation.
pub fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

pub fn is_jarvis(word: &str) -> bool {
    JARVIS.contains(&word)
}

/// `text` without the wake phrase in front ("a jarvis what's running" →
/// "What's running"), and whether there was one.
pub fn strip_wake(text: &str) -> (String, bool) {
    let raw: Vec<&str> = text.split_whitespace().collect();
    let w = words(text);
    // "Jarvis" first, or after one word (the recognizer's "hey"), or after
    // two filler words: everything up to it is the wake phrase.
    let Some(i) = w.iter().take(3).position(|x| is_jarvis(x)) else {
        return (text.trim().to_string(), false);
    };
    if i == 2 && !w[..2].iter().all(|x| FILLER.contains(&x.as_str())) {
        return (text.trim().to_string(), false);
    }
    (capitalize(&raw[i + 1..].join(" ")), true)
}

/// `text` with a capital first letter.
pub fn capitalize(text: &str) -> String {
    let t = text.trim();
    let mut c = t.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_phrase_comes_off() {
        assert_eq!(
            strip_wake("A jarvis what's running"),
            ("What's running".into(), true)
        );
        assert_eq!(
            strip_wake("Page jarvis what's running"),
            ("What's running".into(), true)
        );
        assert_eq!(strip_wake("Your jarvis"), (String::new(), true));
        assert_eq!(
            strip_wake("I told jarvis to do that"),
            ("I told jarvis to do that".into(), false)
        );
        assert_eq!(strip_wake("Jarvis, stop."), ("Stop.".into(), true));
        assert_eq!(words("Yeah, do THAT!"), ["yeah", "do", "that"]);
    }
}
