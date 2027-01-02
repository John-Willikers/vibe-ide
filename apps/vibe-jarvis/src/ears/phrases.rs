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

/// What the user told him to do with himself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// "Fuck off", "never mind": stop at once, drop the question.
    Dismiss,
    /// "Hold up", "stop": stop talking, and listen.
    Stop,
    /// "Go quiet for an hour": mute the wake word for this many minutes.
    Quiet(u32),
    /// "You can listen again": unmute.
    Unmute,
}

/// How long "go quiet" lasts without a duration.
pub const DEFAULT_QUIET_MINUTES: u32 = 60;
/// Longest quiet (a day).
pub const MAX_QUIET_MINUTES: u32 = 24 * 60;

const DISMISS: [&[&str]; 11] = [
    &["fuck", "off"],
    &["never", "mind"],
    &["nevermind"],
    &["forget", "it"],
    &["piss", "off"],
    &["go", "away"],
    &["cancel", "that"],
    &["scratch", "that"],
    &["nothing"],
    &["not", "you"],
    &["wasn't", "talking", "to", "you"],
];

/// Done talking ("that's all", "thanks, that's it"): like [`DISMISS`],
/// but only when there's little else (one more word).
const DONE: [&[&str]; 13] = [
    &["that's", "all"],
    &["that'll", "be", "all"],
    &["thanks", "that's", "it"],
    &["thank", "you", "that's", "it"],
    &["that's", "it", "for", "now"],
    &["that's", "all", "for", "now"],
    &["we're", "good"],
    &["we're", "done"],
    &["i'm", "done"],
    &["i'm", "good", "thanks"],
    &["catch", "you", "later"],
    &["see", "you", "later"],
    &["peace", "out"],
];

/// Signing off to him by name ("later Jarvis", "thanks Jarvis"): the end
/// of a conversation ([`sign_off`]).
const SIGN_OFF: [&[&str]; 9] = [
    &["later", "jarvis"],
    &["laters", "jarvis"],
    &["bye", "jarvis"],
    &["goodbye", "jarvis"],
    &["thanks", "jarvis"],
    &["thank", "you", "jarvis"],
    &["cheers", "jarvis"],
    &["see", "you", "jarvis"],
    &["see", "ya", "jarvis"],
];

const STOP: [&[&str]; 10] = [
    &["stop"],
    &["stop", "talking"],
    &["hold", "up"],
    &["hold", "on"],
    &["wait"],
    &["shush"],
    &["shut", "up"],
    &["be", "quiet"],
    &["enough"],
    &["that's", "enough"],
];

/// Muting phrases (a duration may follow: "for an hour").
const QUIET: [&[&str]; 12] = [
    &["go", "quiet"],
    &["be", "quiet", "for"],
    &["stay", "quiet"],
    &["keep", "quiet"],
    &["quiet", "for"],
    &["shut", "up", "for"],
    &["mute"],
    &["stop", "listening"],
    &["don't", "listen"],
    &["leave", "me", "alone"],
    &["go", "to", "sleep"],
    &["take", "a", "break"],
];

const UNMUTE: [&[&str]; 7] = [
    &["unmute"],
    &["you", "can", "listen", "again"],
    &["listen", "again"],
    &["start", "listening"],
    &["wake", "up"],
    &["i'm", "back"],
    &["come", "back"],
];

/// Where `phrase` starts in `w`, if it is there.
fn find(w: &[String], phrase: &[&str]) -> Option<usize> {
    (0..=w.len().checked_sub(phrase.len())?)
        .find(|&i| phrase.iter().enumerate().all(|(k, p)| w[i + k] == *p))
}

/// `w` is little more than `phrase` (at most `slack` other words: "oh
/// never mind", "just stop").
fn is(w: &[String], phrase: &[&str], slack: usize) -> bool {
    find(w, phrase).is_some() && w.len() <= phrase.len() + slack
}

/// What `text` tells him to do with himself, if anything.
pub fn command(text: &str) -> Option<Command> {
    // Politeness and fillers don't change what it means.
    let w: Vec<String> = words(text)
        .into_iter()
        .filter(|x| {
            !matches!(
                x.as_str(),
                "please"
                    | "jarvis"
                    | "just"
                    | "now"
                    | "ok"
                    | "okay"
                    | "oh"
                    | "uh"
                    | "um"
                    | "hey"
                    | "yo"
                    | "so"
                    | "alright"
                    | "right"
            )
        })
        .collect();
    if w.is_empty() {
        return None;
    }
    for q in QUIET {
        // At the front ("go quiet for an hour", "can you go quiet"), not
        // inside another sentence ("the kids won't go to sleep").
        if let Some(i) = find(&w, q).filter(|i| *i <= 2) {
            let rest = &w[i + q.len()..];
            let rest = rest.strip_prefix(&["for".to_string()]).unwrap_or(rest);
            let minutes = minutes_of(rest).unwrap_or(DEFAULT_QUIET_MINUTES);
            return Some(Command::Quiet(minutes.clamp(1, MAX_QUIET_MINUTES)));
        }
    }
    if UNMUTE.iter().any(|p| is(&w, p, 2)) {
        return Some(Command::Unmute);
    }
    if DISMISS.iter().any(|p| is(&w, p, 2)) || DONE.iter().any(|p| is(&w, p, 1)) {
        return Some(Command::Dismiss);
    }
    if STOP.iter().any(|p| is(&w, p, 1)) {
        return Some(Command::Stop);
    }
    None
}

/// `text` (the whole transcript, wake phrase and all) signs off to him by
/// name: "later Jarvis", "thanks Jarvis". Only a conversation's end: out
/// of one, "hey Jarvis" in front of it is a call (and "later" holds what
/// he brought up).
pub fn sign_off(text: &str) -> bool {
    let w: Vec<String> = words(text)
        .into_iter()
        .filter(|x| {
            !matches!(
                x.as_str(),
                "ok" | "okay" | "alright" | "oh" | "well" | "boss"
            )
        })
        .map(|x| if is_jarvis(&x) { "jarvis".into() } else { x })
        .collect();
    SIGN_OFF.iter().any(|p| is(&w, p, 1))
}

/// What the user says about what he brought up on his own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// "Not right now", "give me a sec": keep it (and what comes after)
    /// for later.
    Hold,
    /// "Okay, go ahead", "what you got?": out with it.
    Resume,
}

const HOLD: [&[&str]; 14] = [
    &["not", "right", "now"],
    &["not", "now"],
    &["give", "me", "a", "sec"],
    &["give", "me", "a", "second"],
    &["give", "me", "a", "minute"],
    &["give", "me", "a", "moment"],
    &["one", "sec"],
    &["one", "second"],
    &["just", "a", "sec"],
    &["just", "a", "second"],
    &["in", "a", "minute"],
    &["later"],
    &["tell", "me", "later"],
    &["not", "yet"],
];

const RESUME: [&[&str]; 14] = [
    &["go", "ahead"],
    &["what", "you", "got"],
    &["what've", "you", "got"],
    &["what", "have", "you", "got"],
    &["what", "do", "you", "got"],
    &["what", "do", "you", "have"],
    &["whatcha", "got"],
    &["what", "was", "it"],
    &["what", "is", "it"],
    &["let's", "hear", "it"],
    &["go", "on"],
    &["i'm", "ready"],
    &["shoot"],
    &["okay", "go"],
];

/// What `text` says about what he wanted to bring up, if anything: hold
/// it ("not right now") or out with it ("what you got?").
pub fn hold(text: &str) -> Option<Hold> {
    let w: Vec<String> = words(text)
        .into_iter()
        .filter(|x| {
            !matches!(
                x.as_str(),
                "please"
                    | "jarvis"
                    | "oh"
                    | "uh"
                    | "um"
                    | "hey"
                    | "yo"
                    | "so"
                    | "alright"
                    | "boss"
                    | "sure"
                    | "yeah"
                    | "ok"
                    | "then"
            )
        })
        .collect();
    if w.is_empty() {
        return None;
    }
    if HOLD.iter().any(|p| is(&w, p, 1)) {
        return Some(Hold::Hold);
    }
    // "Okay, go ahead": "okay" is part of the phrase only when it's all.
    let bare: Vec<String> = w.iter().filter(|x| *x != "okay").cloned().collect();
    if RESUME.iter().any(|p| is(&w, p, 1) || is(&bare, p, 1)) {
        return Some(Hold::Resume);
    }
    None
}

/// A number word's value ("twenty" 20, "5" 5).
fn number(word: &str) -> Option<u32> {
    if let Ok(n) = word.parse() {
        return Some(n);
    }
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    if let Some(i) = ONES.iter().position(|x| *x == word) {
        return Some(i as u32);
    }
    TENS.iter()
        .position(|x| *x == word)
        .map(|i| (i as u32 + 2) * 10)
}

/// Minutes in a spoken duration ("an hour", "twenty five minutes", "half
/// an hour", "an hour and a half", "a bit", "2 hours").
pub fn minutes_of(w: &[String]) -> Option<u32> {
    let w: Vec<&str> = w.iter().map(String::as_str).collect();
    let has = |x: &str| w.contains(&x);
    if has("half") && (has("hour") || has("hours")) {
        // "half an hour" / "an hour and a half" / "two and a half hours".
        let whole = w
            .iter()
            .take_while(|x| **x != "and" && **x != "half")
            .find_map(|x| number(x))
            .unwrap_or(if w.first() == Some(&"half") { 0 } else { 1 });
        return Some(whole * 60 + 30);
    }
    if has("bit") || has("while") {
        return Some(30);
    }
    if has("day") || has("night") || has("today") || has("tonight") {
        return Some(8 * 60);
    }
    // A number, maybe two words ("twenty five"); "a"/"an" is one.
    let mut n: Option<u32> = None;
    let mut unit = None;
    for x in &w {
        match *x {
            "a" | "an" if n.is_none() => n = Some(1),
            "few" | "couple" => n = Some(if *x == "few" { 3 } else { 2 }),
            "minute" | "minutes" | "min" | "mins" => {
                unit = Some(1);
                break;
            }
            "hour" | "hours" | "hr" | "hrs" => {
                unit = Some(60);
                break;
            }
            other => {
                if let Some(v) = number(other) {
                    n = Some(match n {
                        Some(t) if t >= 20 && t % 10 == 0 && v < 10 => t + v,
                        _ => v,
                    });
                }
            }
        }
    }
    Some(n? * unit?)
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

    #[test]
    fn hold_and_resume() {
        use super::Hold::{Hold, Resume};
        assert_eq!(hold("Not right now"), Some(Hold));
        assert_eq!(hold("Not right now, Jarvis."), Some(Hold));
        assert_eq!(hold("Give me a sec"), Some(Hold));
        assert_eq!(hold("Give me a second, boss"), Some(Hold));
        assert_eq!(hold("Later"), Some(Hold));
        assert_eq!(hold("Okay, go ahead"), Some(Resume));
        assert_eq!(hold("Go ahead"), Some(Resume));
        assert_eq!(hold("What you got?"), Some(Resume));
        assert_eq!(hold("Alright, what have you got?"), Some(Resume));
        assert_eq!(hold("What do you got"), Some(Resume));
        // Not these.
        assert_eq!(hold("Go ahead and merge the parser branch"), None);
        assert_eq!(hold("What's running on the server right now"), None);
        assert_eq!(hold("I'll do it later tonight after the build"), None);
        assert_eq!(hold("Okay"), None);
        assert_eq!(hold(""), None);
        // Other commands don't take them.
        assert_eq!(command("Not right now"), None);
        assert_eq!(command("What you got?"), None);
    }

    #[test]
    fn commands() {
        use Command::*;
        assert_eq!(command("Fuck off"), Some(Dismiss));
        assert_eq!(command("That's all"), Some(Dismiss));
        assert_eq!(command("Thanks, that's it."), Some(Dismiss));
        assert_eq!(command("Okay we're good"), Some(Dismiss));
        assert_eq!(command("Alright, I'm done"), Some(Dismiss));
        assert_eq!(command("That's all the tests are doing"), None);
        assert_eq!(command("Yeah that's it"), None);
        assert!(sign_off("Later Jarvis"));
        assert!(sign_off("Okay thanks Jarvis."));
        assert!(sign_off("Alright later jervis"));
        assert!(!sign_off("Later"));
        assert!(!sign_off("Thanks Jarvis what's running on the server"));
        assert_eq!(command("Oh never mind"), Some(Dismiss));
        assert_eq!(command("Nevermind"), Some(Dismiss));
        assert_eq!(command("Hold up"), Some(Stop));
        assert_eq!(command("Jarvis stop"), Some(Stop));
        assert_eq!(command("Be quiet"), Some(Stop));
        assert_eq!(command("Go quiet for an hour"), Some(Quiet(60)));
        assert_eq!(command("Go quiet"), Some(Quiet(DEFAULT_QUIET_MINUTES)));
        assert_eq!(command("Be quiet for twenty five minutes"), Some(Quiet(25)));
        assert_eq!(command("Shut up for 2 hours"), Some(Quiet(120)));
        assert_eq!(command("Stay quiet for half an hour"), Some(Quiet(30)));
        assert_eq!(command("Go quiet for an hour and a half"), Some(Quiet(90)));
        assert_eq!(command("Mute for a bit"), Some(Quiet(30)));
        assert_eq!(command("Can you go quiet for ten minutes"), Some(Quiet(10)));
        assert_eq!(
            command("Go quiet for the rest of the day"),
            Some(Quiet(480))
        );
        assert_eq!(
            command("Stop listening for a couple of hours"),
            Some(Quiet(120))
        );
        assert_eq!(command("You can listen again"), Some(Unmute));
        assert_eq!(command("Wake up"), Some(Unmute));
        // Not commands.
        assert_eq!(command("What's running"), None);
        assert_eq!(command("The kids won't go to sleep"), None);
        assert_eq!(command("Stop the build on the server"), None);
        assert_eq!(command("Never mind the tests, merge it"), None);
        assert_eq!(command(""), None);
        assert_eq!(minutes_of(&words("forty minutes")), Some(40));
        assert_eq!(minutes_of(&words("an hour")), Some(60));
        assert_eq!(minutes_of(&words("a few minutes")), Some(3));
        assert_eq!(minutes_of(&words("banana")), None);
    }
}
