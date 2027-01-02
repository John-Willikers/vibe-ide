//! Text for the ear: [`speakable`] turns an answer into what should be
//! read out (no markdown, code, links, paths or ids; numbers, `#212`,
//! "vs", "e.g." and the like in words), and [`chunks`] cuts that into the
//! pieces the speaker synthesizes one after another, each with the pause
//! that follows it.

/// Extra silence after a sentence: Kokoro leaves about 0.2 s of its own
/// around each piece, so a sentence gap is about a quarter second.
pub const SENTENCE_PAUSE_MS: u32 = 40;
/// Extra silence after a paragraph (about 0.4 s in all).
pub const PARAGRAPH_PAUSE_MS: u32 = 200;

/// Pieces shorter than this are joined to the next one: Kokoro sounds
/// weak on very short utterances ("Yes." alone).
const MIN_CHUNK: usize = 24;
/// ...except the very first, if it has this much: it is what he waits for.
const MIN_FIRST: usize = 12;
/// Longer sentences are cut at a comma or a dash near the middle.
const MAX_CHUNK: usize = 260;
/// A first sentence longer than this is cut at its first comma (or the
/// like) after a few words.
const FIRST_MAX: usize = 120;

/// A piece of speech and the silence after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub text: String,
    pub pause_ms: u32,
}

/// `text` as it should be read out: sentences, paragraphs separated by
/// `\n`. Empty when nothing is left to say.
pub fn speakable(text: &str) -> String {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        if line.is_empty() {
            if !cur.is_empty() {
                paragraphs.push(std::mem::take(&mut cur));
            }
            continue;
        }
        // Tables and rules aren't read.
        if line.starts_with('|')
            || line
                .chars()
                .all(|c| matches!(c, '-' | '*' | '_' | '=' | ' '))
        {
            continue;
        }
        let spoken = clean_line(strip_marker(line));
        if spoken.is_empty() {
            continue;
        }
        if !cur.is_empty() {
            if !cur.ends_with(['.', '!', '?', ':', ';', ',', '…']) {
                cur.push('.');
            }
            cur.push(' ');
        }
        cur.push_str(&spoken);
    }
    if !cur.is_empty() {
        paragraphs.push(cur);
    }
    paragraphs.join("\n")
}

/// A line without its heading, bullet, number or quote marker.
fn strip_marker(line: &str) -> &str {
    // "## Heading", not "#212".
    let hashes = line.trim_start_matches('#');
    let mut l = if hashes.len() < line.len() && (hashes.is_empty() || hashes.starts_with(' ')) {
        hashes.trim_start()
    } else {
        line
    };
    loop {
        let before = l;
        for p in ["- ", "* ", "• ", "+ ", "> "] {
            if let Some(rest) = l.strip_prefix(p) {
                l = rest.trim_start();
            }
        }
        // "1. " / "2) "
        let digits = l.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && digits <= 2 {
            let rest = &l[digits..];
            if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                l = r.trim_start();
            }
        }
        // "- [ ] task"
        for p in ["[ ] ", "[x] ", "[X] "] {
            if let Some(rest) = l.strip_prefix(p) {
                l = rest;
            }
        }
        if l == before {
            return l;
        }
    }
}

/// One line's words for the ear.
fn clean_line(line: &str) -> String {
    let line = links(line);
    let line = line
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "")
        .replace(" - ", ", ")
        .replace(" – ", " — ")
        .replace("->", " to ")
        .replace("=>", " to ")
        .replace('→', " to ")
        .replace(" & ", " and ")
        .replace(['(', ')', '[', ']'], ", ");
    let mut out: Vec<String> = Vec::new();
    for w in line.split_whitespace() {
        let prev = out.last().map(|p| p.to_lowercase());
        if let Some(said) = word(w, prev.as_deref())
            && !said.is_empty()
        {
            out.push(said);
        }
    }
    tidy(&out.join(" "))
}

/// `[text](url)` → `text`; `![alt](url)` → nothing.
fn links(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find("](").map(|i| open + i) else {
            break;
        };
        let Some(end) = rest[close..].find(')').map(|i| close + i) else {
            break;
        };
        let image = rest[..open].ends_with('!');
        let before = if image {
            &rest[..open - 1]
        } else {
            &rest[..open]
        };
        out.push_str(before);
        if !image {
            out.push_str(&rest[open + 1..close]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Punctuation around a word, kept as is.
fn split_punct(w: &str) -> (&str, &str, &str) {
    let is_mark = |c: char| {
        matches!(
            c,
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '“' | '”' | '\'' | '…'
        )
    };
    let start = w.find(|c: char| !is_mark(c)).unwrap_or(w.len());
    let core_end = w[start..].rfind(|c: char| !is_mark(c)).map_or(start, |i| {
        start + i + w[start + i..].chars().next().map_or(1, char::len_utf8)
    });
    (&w[..start], &w[start..core_end], &w[core_end..])
}

const FILE_EXTS: &[&str] = &[
    "rs", "md", "toml", "json", "jsonl", "py", "ts", "tsx", "js", "sh", "ps1", "txt", "yml",
    "yaml", "lock", "cs", "gd", "tscn", "exe", "dll", "so", "wav", "png", "html", "css", "log",
    "cfg", "ini", "xml", "csv", "bat", "cpp", "h", "c", "go", "java", "kt", "swift",
];

/// One whitespace-separated word as said (`None`/empty: skipped). `prev`
/// is the word said before it, lowercase.
fn word(w: &str, prev: Option<&str>) -> Option<String> {
    let lower = w.to_lowercase();
    let bare = lower.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '!' | '?' | '"'));
    // Fixed phrases (their own dots are part of them).
    let phrase = match bare.trim_end_matches('.') {
        "e.g" => Some("for example"),
        "i.e" => Some("that is"),
        "etc" => Some("and so on"),
        "vs" => Some("versus"),
        "approx" => Some("about"),
        "w/" => Some("with"),
        "w/o" => Some("without"),
        "&" => Some("and"),
        "+" => Some("plus"),
        "=" => Some("is"),
        "~" => Some("about"),
        "/" | "|" | "-" | "*" | "•" | "#" => Some(""),
        _ => None,
    };
    if let Some(p) = phrase {
        let (_, _, after) = split_punct(w);
        let after = after.trim_start_matches('.');
        // "etc." at the end of a sentence keeps its full stop.
        let end = if after.is_empty() && bare.ends_with("etc.") {
            "."
        } else {
            ""
        };
        return Some(format!("{p}{after}{end}"));
    }
    let (lead, core, trail) = split_punct(w);
    if core.is_empty() {
        // Marks alone (a comma left by a bracket): kept for tidy().
        return Some(w.to_string());
    }
    let said = core_word(core, prev)?;
    if said.is_empty() {
        // Keep the sentence's end when the word goes.
        return Some(
            trail
                .chars()
                .filter(|c| matches!(c, '.' | '!' | '?'))
                .collect(),
        );
    }
    Some(format!("{lead}{said}{trail}"))
}

fn core_word(core: &str, prev: Option<&str>) -> Option<String> {
    // A blob (a hash, base64, a wall of numerals): not read out.
    if core.chars().nth(vibe_voice::g2p::MAX_WORD).is_some() {
        return Some(String::new());
    }
    let lower = core.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.") {
        return Some("a link".into());
    }
    // `#212`: an issue (or a PR, already said).
    if let Some(n) = core.strip_prefix('#')
        && !n.is_empty()
        && n.chars().all(|c| c.is_ascii_digit())
    {
        let num = number_text(n);
        let said_kind = matches!(
            prev,
            Some("issue" | "issues" | "pr" | "prs" | "request" | "and" | "or" | "number")
        );
        return Some(if said_kind {
            num
        } else {
            format!("issue {num}")
        });
    }
    if is_path(core) {
        return Some(String::new());
    }
    if is_id(core) {
        return Some(String::new());
    }
    // `and/or`, `yes/no`.
    if let Some((a, b)) = core.split_once('/')
        && !a.is_empty()
        && !b.is_empty()
        && a.chars().all(char::is_alphabetic)
        && b.chars().all(char::is_alphabetic)
    {
        return Some(format!("{a} or {b}"));
    }
    if let Some(n) = numberish(core, prev) {
        return Some(n);
    }
    // snake_case and stray marks.
    let out: String = core
        .chars()
        .map(|c| if c == '_' || c == '*' { ' ' } else { c })
        .filter(|c| {
            c.is_alphanumeric() || matches!(c, ' ' | '\'' | '’' | '-' | '.' | ',' | '—' | '…')
        })
        .collect();
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    // Numbers left inside (`v2`, `3x`): in words too.
    if out.chars().any(|c| c.is_ascii_digit()) {
        return Some(digits_in(&out));
    }
    Some(out)
}

/// A file path (`src/main.rs`, `C:\x`, `~/y`, `vibe/0691295a`, `main.rs`).
fn is_path(w: &str) -> bool {
    if w.starts_with("~/") || w.starts_with("./") || w.starts_with("../") || w.contains('\\') {
        return true;
    }
    if fraction(w).is_some() {
        return false;
    }
    let slashes = w.matches('/').count();
    if slashes >= 2
        || (slashes == 1
            && w.chars()
                .any(|c| c.is_ascii_digit() || c == '.' || c == '_' || c == '-'))
    {
        return true;
    }
    if slashes == 1 && w.starts_with('/') {
        return true;
    }
    // `main.rs`, `Cargo.toml`
    if let Some((stem, ext)) = w.rsplit_once('.')
        && !stem.is_empty()
        && FILE_EXTS.contains(&ext.to_lowercase().as_str())
        && !stem.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

/// `24/7`, `1/2`, `3/5`: numerals on both sides of one slash.
fn fraction(w: &str) -> Option<(&str, &str)> {
    let (a, b) = w.split_once('/')?;
    let num = |s: &str| !s.is_empty() && s.len() <= 6 && s.chars().all(|c| c.is_ascii_digit());
    (num(a) && num(b)).then_some((a, b))
}

/// A commit hash, a session id or a uuid.
fn is_id(w: &str) -> bool {
    let hex = |s: &str| {
        s.len() >= 7
            && s.chars().all(|c| c.is_ascii_hexdigit())
            && s.chars().any(|c| c.is_ascii_digit())
            && s.chars().any(|c| c.is_ascii_alphabetic())
    };
    hex(w)
        || (w.matches('-').count() >= 2
            && w.split('-')
                .filter(|p| !p.is_empty())
                .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
            && w.len() >= 16)
}

/// Numbers, times, versions, percents, ordinals and money in words.
fn numberish(w: &str, prev: Option<&str>) -> Option<String> {
    if !w.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    // Versions: v1.0, v2
    if let Some(v) = w.strip_prefix(['v', 'V'])
        && !v.is_empty()
        && v.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return Some(format!("version {}", dotted(v)));
    }
    if let Some(n) = w.strip_prefix('$') {
        return numberish(n, prev).map(|n| format!("{n} dollars"));
    }
    if let Some(n) = w.strip_suffix('%') {
        return numberish(n, prev).map(|n| format!("{n} percent"));
    }
    if let Some(n) = w.strip_prefix('~') {
        return numberish(n, prev).map(|n| format!("about {n}"));
    }
    if let Some(n) = w.strip_suffix(['x', '×'])
        && n.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !n.is_empty()
    {
        return Some(format!("{} times", dotted(n)));
    }
    // 3:45
    if let Some((h, m)) = w.split_once(':')
        && h.len() <= 2
        && m.len() == 2
        && h.chars().all(|c| c.is_ascii_digit())
        && m.chars().all(|c| c.is_ascii_digit())
    {
        let h = number_text(h);
        return Some(match m {
            "00" => format!("{h} o'clock"),
            m if m.starts_with('0') => format!("{h} oh {}", number_text(&m[1..])),
            m => format!("{h} {}", number_text(m)),
        });
    }
    // 1st, 2nd, 23rd, 4th
    for suf in ["st", "nd", "rd", "th"] {
        if let Some(n) = w.strip_suffix(suf)
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
        {
            return n.parse().ok().map(ordinal);
        }
    }
    // 1,234 and 12.5
    let plain = w.replace(',', "");
    if !plain.is_empty()
        && plain.chars().all(|c| c.is_ascii_digit() || c == '.')
        && plain.matches('.').count() <= 1
        && !plain.starts_with('.')
        && !plain.ends_with('.')
    {
        if !plain.contains('.')
            && plain.len() == 4
            && matches!(
                prev,
                Some("in" | "since" | "of" | "by" | "from" | "until" | "year")
            )
            && let Ok(y) = plain.parse::<u64>()
            && (1100..2100).contains(&y)
        {
            return Some(year(y));
        }
        return Some(dotted(&plain));
    }
    if let Some((a, b)) = fraction(w) {
        return Some(match (a, b) {
            ("24", "7") => "twenty-four seven".to_string(),
            ("1", "2") => "a half".to_string(),
            ("1", "3") => "a third".to_string(),
            ("2", "3") => "two thirds".to_string(),
            ("1", "4") => "a quarter".to_string(),
            ("3", "4") => "three quarters".to_string(),
            // 3/5 tests: "three out of five".
            (a, b) => format!("{} out of {}", number_text(a), number_text(b)),
        });
    }
    // 2-3, 10-20: "two to three"
    if let Some((a, b)) = w.split_once('-')
        && !a.is_empty()
        && !b.is_empty()
        && a.chars().all(|c| c.is_ascii_digit())
        && b.chars().all(|c| c.is_ascii_digit())
    {
        return Some(format!("{} to {}", number_text(a), number_text(b)));
    }
    None
}

/// `1.5` → "one point five"; `1.2.3` → "one point two point three".
fn dotted(n: &str) -> String {
    let mut parts = n.split('.');
    let first = parts.next().map(number_text).unwrap_or_default();
    let rest: Vec<String> = parts
        .map(|p| {
            if p.len() > 1 && !n.starts_with('v') {
                p.chars()
                    .map(|d| number_text(&d.to_string()))
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                number_text(p)
            }
        })
        .collect();
    if rest.is_empty() {
        first
    } else {
        format!("{first} point {}", rest.join(" point "))
    }
}

/// Digit runs inside a word, in words: `v2` → "v two".
fn digits_in(w: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for c in w.chars() {
        if c.is_ascii_digit() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            out.push(' ');
            out.push_str(&number_text(&run));
            out.push(' ');
            run.clear();
        }
        // `opus-5-5`: the dashes are spaces.
        out.push(if c == '-' { ' ' } else { c });
    }
    if !run.is_empty() {
        out.push(' ');
        out.push_str(&number_text(&run));
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A digit string in words (long ones digit by digit).
fn number_text(n: &str) -> String {
    if n.is_empty() {
        return String::new();
    }
    if n.len() > 12 || (n.len() > 1 && n.starts_with('0')) {
        return n
            .chars()
            .filter_map(|d| d.to_digit(10))
            .map(|d| ONES[d as usize].to_string())
            .collect::<Vec<_>>()
            .join(" ");
    }
    n.parse().map(number_words).unwrap_or_default()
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
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// `212` → "two hundred twelve".
pub fn number_words(n: u64) -> String {
    fn below_thousand(n: u64) -> String {
        let mut parts = Vec::new();
        if n >= 100 {
            parts.push(format!("{} hundred", ONES[(n / 100) as usize]));
        }
        let r = n % 100;
        if r > 0 || n == 0 {
            parts.push(if r < 20 {
                ONES[r as usize].to_string()
            } else if r % 10 == 0 {
                TENS[(r / 10) as usize].to_string()
            } else {
                format!("{}-{}", TENS[(r / 10) as usize], ONES[(r % 10) as usize])
            });
        }
        parts.join(" ")
    }
    if n < 1000 {
        return below_thousand(n);
    }
    let mut parts = Vec::new();
    let mut rest = n;
    for (scale, name) in [
        (1_000_000_000_000, "trillion"),
        (1_000_000_000, "billion"),
        (1_000_000, "million"),
        (1_000, "thousand"),
    ] {
        if rest >= scale {
            parts.push(format!("{} {name}", below_thousand(rest / scale)));
            rest %= scale;
        }
    }
    if rest > 0 {
        parts.push(below_thousand(rest));
    }
    parts.join(" ")
}

/// `1999` → "nineteen ninety-nine", `2005` → "two thousand five",
/// `2027` → "twenty twenty-seven".
fn year(y: u64) -> String {
    let (hi, lo) = (y / 100, y % 100);
    if (2000..2010).contains(&y) {
        return number_words(y);
    }
    match lo {
        0 => format!("{} hundred", number_words(hi)),
        1..=9 => format!("{} oh {}", number_words(hi), number_words(lo)),
        _ => format!("{} {}", number_words(hi), number_words(lo)),
    }
}

/// `3` → "third".
fn ordinal(n: u64) -> String {
    let words = number_words(n);
    let (head, last) = match words.rfind([' ', '-']) {
        Some(i) => words.split_at(i + 1),
        None => ("", words.as_str()),
    };
    let last = match last {
        "one" => "first".to_string(),
        "two" => "second".to_string(),
        "three" => "third".to_string(),
        "five" => "fifth".to_string(),
        "eight" => "eighth".to_string(),
        "nine" => "ninth".to_string(),
        "twelve" => "twelfth".to_string(),
        w if w.ends_with('y') => format!("{}ieth", &w[..w.len() - 1]),
        w => format!("{w}th"),
    };
    format!("{head}{last}")
}

/// Commas and stops that the removals left doubled or dangling.
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, ',' | '.' | '!' | '?' | ';' | ':') {
            while out.ends_with(' ') {
                out.pop();
            }
            if out.ends_with(',') && c != ',' {
                out.pop();
            } else if c == ',' && (out.is_empty() || out.ends_with([',', '.', '!', '?', ';', ':']))
            {
                continue;
            }
        } else if c != ' ' && out.ends_with([',', ';', ':']) {
            out.push(' ');
        }
        if c == ' ' && out.ends_with(' ') {
            continue;
        }
        out.push(c);
    }
    let out = out
        .trim()
        .trim_start_matches([',', ';', ':', ' '])
        .trim_end_matches([',', ';', ' ']);
    out.to_string()
}

/// [`speakable`] text cut into pieces: sentences (very short ones joined
/// to the next, very long ones cut at a comma), each with its pause.
pub fn chunks(spoken: &str) -> Vec<Chunk> {
    let mut out = Vec::new();
    let paragraphs: Vec<&str> = spoken
        .split('\n')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    for (pi, p) in paragraphs.iter().enumerate() {
        // (text, whether it ends a sentence)
        let mut pieces: Vec<(String, bool)> = Vec::new();
        for s in sentences(p) {
            let mut parts = cut_long(&s);
            // The very first piece is kept short: it is what he waits for.
            if out.is_empty() && pieces.is_empty() && parts[0].len() > FIRST_MAX {
                let first = cut_first(&parts[0]);
                parts.splice(0..1, first);
            }
            let n = parts.len();
            for (i, part) in parts.into_iter().enumerate() {
                let ends = i + 1 == n;
                let min = if out.is_empty() && pieces.len() == 1 {
                    MIN_FIRST
                } else {
                    MIN_CHUNK
                };
                match pieces.last_mut() {
                    Some((last, last_ends)) if last.len() < min => {
                        last.push(' ');
                        last.push_str(&part);
                        *last_ends = ends;
                    }
                    _ => pieces.push((part, ends)),
                }
            }
        }
        // A short last piece goes with the one before it.
        if pieces.len() > 1 && pieces.last().is_some_and(|(l, _)| l.len() < MIN_CHUNK) {
            let (last, ends) = pieces.pop().unwrap_or_default();
            if let Some((prev, prev_ends)) = pieces.last_mut() {
                prev.push(' ');
                prev.push_str(&last);
                *prev_ends = ends;
            }
        }
        let n = pieces.len();
        for (i, (text, ends)) in pieces.into_iter().enumerate() {
            let pause_ms = if i + 1 < n {
                // A cut inside a sentence gets only Kokoro's own gap.
                if ends { SENTENCE_PAUSE_MS } else { 0 }
            } else if pi + 1 < paragraphs.len() {
                PARAGRAPH_PAUSE_MS
            } else {
                0
            };
            out.push(Chunk { text, pause_ms });
        }
    }
    out
}

/// A long first sentence cut at its first comma, colon, semicolon or dash
/// after a few words, so the first sound comes quickly.
fn cut_first(s: &str) -> Vec<String> {
    let cut = s
        .char_indices()
        .find(|(i, c)| {
            matches!(c, ',' | ';' | ':' | '—') && (30..=110).contains(i) && i + 30 < s.len()
        })
        .map(|(i, c)| i + c.len_utf8());
    match cut {
        Some(i) => {
            let (a, b) = s.split_at(i);
            vec![a.trim().to_string(), b.trim().to_string()]
        }
        None => vec![s.to_string()],
    }
}

/// Words a full stop after doesn't end a sentence.
pub(crate) const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "dr", "st", "jr", "sr", "no", "vol", "fig",
];

/// A paragraph's sentences.
pub fn sentences(p: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let words: Vec<&str> = p.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
        let core = w.trim_end_matches(['"', '”', '\'', ')']);
        let ends = core.ends_with(['.', '!', '?', '…']);
        if !ends {
            continue;
        }
        let stem = core.trim_end_matches(['.', '!', '?', '…']).to_lowercase();
        let abbreviation = core.ends_with('.')
            && !core.ends_with("..")
            && (ABBREVIATIONS.contains(&stem.as_str())
                || (stem.chars().count() == 1 && stem.chars().all(char::is_alphabetic)));
        // The next word starts a sentence (or there is none).
        let next_starts = words
            .get(i + 1)
            .and_then(|n| n.trim_start_matches(['"', '“', '\'', '(']).chars().next())
            .is_none_or(|c| c.is_uppercase() || c.is_ascii_digit());
        if !abbreviation && next_starts {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A sentence longer than [`MAX_CHUNK`] cut at the comma, semicolon or
/// dash nearest its middle (again while still too long).
fn cut_long(s: &str) -> Vec<String> {
    if s.len() <= MAX_CHUNK {
        return vec![s.to_string()];
    }
    let mid = s.len() / 2;
    let best = s
        .char_indices()
        .filter(|(i, c)| matches!(c, ',' | ';' | '—') && *i > 20 && *i + 20 < s.len())
        .min_by_key(|(i, _)| i.abs_diff(mid))
        .map(|(i, c)| i + c.len_utf8());
    match best {
        Some(cut) => {
            let (a, b) = s.split_at(cut);
            let mut v = cut_long(a.trim());
            v.extend(cut_long(b.trim()));
            v
        }
        // No mark to cut at: Kokoro splits it itself.
        None => vec![s.to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_goes() {
        assert_eq!(
            speakable("## Heads up\n- **two** sessions wait\n- see https://x.y/z\n\n`cargo` ok"),
            "Heads up. two sessions wait. see a link\ncargo ok"
        );
        assert_eq!(speakable("  \n\n "), "");
        assert_eq!(
            speakable("1. First thing\n2) Second thing\n- [x] done one"),
            "First thing. Second thing. done one"
        );
        assert_eq!(
            speakable("Before\n```rust\nfn main() {}\n```\nAfter"),
            "Before. After"
        );
        assert_eq!(speakable("| a | b |\n|---|---|\nText\n---"), "Text");
        assert_eq!(
            speakable("See [the docs](https://x.y) and ![shot](a.png) now."),
            "See the docs and now."
        );
        assert_eq!(speakable("> quoted *line*"), "quoted line");
    }

    #[test]
    fn issues_paths_and_ids_go_or_get_words() {
        assert_eq!(
            speakable("#212 is done."),
            "issue two hundred twelve is done."
        );
        assert_eq!(
            speakable("Issue #212 and #213."),
            "Issue two hundred twelve and two hundred thirteen."
        );
        assert_eq!(speakable("PR #7 merged."), "PR seven merged.");
        assert_eq!(
            speakable("I changed `src/voice/text.rs` and main.rs today."),
            "I changed and today."
        );
        assert_eq!(speakable("On vibe/0691295a at c42eeff."), "On at.");
        assert_eq!(speakable("Look in C:\\Users\\me, boss."), "Look in boss.");
        assert_eq!(
            speakable("Run `answer_prompt` now."),
            "Run answer prompt now."
        );
        assert_eq!(speakable("yes/no"), "yes or no");
        // Numerals either side of a slash are a fraction, not a path.
        assert_eq!(
            speakable("On call 24/7, half is 1/2, and 3/5 passed."),
            "On call twenty-four seven, half is a half, and three out of five passed."
        );
        assert_eq!(speakable("See 2024/12/01 logs"), "See logs");
        // Blobs aren't read.
        let blob = format!("Hash {} done.", "ab".repeat(40));
        assert_eq!(speakable(&blob), "Hash done.");
        let digits = "9".repeat(3_000);
        assert_eq!(speakable(&format!("It's {digits}.")), "It's.");
    }

    #[test]
    fn abbreviations_and_symbols_in_words() {
        assert_eq!(
            speakable("Rust vs. Go, e.g. speed."),
            "Rust versus Go, for example speed."
        );
        assert_eq!(speakable("Tests, logs, etc."), "Tests, logs, and so on.");
        assert_eq!(
            speakable("This & that, i.e. both."),
            "This and that, that is both."
        );
        assert_eq!(speakable("build -> test"), "build to test");
        assert_eq!(
            speakable("Two sessions (one on the server) wait."),
            "Two sessions, one on the server, wait."
        );
        assert_eq!(speakable("Done 🎉 boss"), "Done boss");
    }

    #[test]
    fn numbers_in_words() {
        assert_eq!(
            speakable("3 sessions, 1,250 tests, 12.5 seconds."),
            "three sessions, one thousand two hundred fifty tests, twelve point five seconds."
        );
        assert_eq!(
            speakable("v1.0 is 2x faster, 95% of the time."),
            "version one point zero is two times faster, ninety-five percent of the time."
        );
        assert_eq!(
            speakable("At 3:45, or 3:05, or 4:00."),
            "At three forty-five, or three oh five, or four o'clock."
        );
        assert_eq!(
            speakable("The 1st and 22nd."),
            "The first and twenty-second."
        );
        assert_eq!(
            speakable("Back in 2027 with 2048 tokens."),
            "Back in twenty twenty-seven with two thousand forty-eight tokens."
        );
        assert_eq!(speakable("2-3 minutes"), "two to three minutes");
        assert_eq!(speakable("Costs $5"), "Costs five dollars");
        assert_eq!(number_words(0), "zero");
        assert_eq!(number_words(1_000_001), "one million one");
        assert_eq!(ordinal(40), "fortieth");
        assert_eq!(year(2005), "two thousand five");
        assert_eq!(year(1900), "nineteen hundred");
    }

    #[test]
    fn sentences_split_at_the_right_stops() {
        assert_eq!(
            sentences("Hey boss. Dr. Smith called! Was it J. Doe? Yes… it was. ok then"),
            [
                "Hey boss.",
                "Dr. Smith called!",
                "Was it J. Doe?",
                "Yes… it was. ok then"
            ]
        );
        assert_eq!(
            sentences("He said \"stop.\" Then left."),
            ["He said \"stop.\"", "Then left."]
        );
    }

    #[test]
    fn chunks_join_short_ones_and_pause() {
        let c = chunks(
            "Yes. The server build went green a minute ago. Two sessions are waiting, boss.\nAnother paragraph starts here, boss.",
        );
        assert_eq!(
            c,
            [
                Chunk {
                    text: "Yes. The server build went green a minute ago.".into(),
                    pause_ms: SENTENCE_PAUSE_MS
                },
                Chunk {
                    text: "Two sessions are waiting, boss.".into(),
                    pause_ms: PARAGRAPH_PAUSE_MS
                },
                Chunk {
                    text: "Another paragraph starts here, boss.".into(),
                    pause_ms: 0
                },
            ]
        );
        // A short tail joins the piece before it.
        let c = chunks("The Godot session is waiting on your review. Go on.");
        assert_eq!(c.len(), 1);
        assert!(chunks("").is_empty());
    }

    #[test]
    fn the_first_piece_is_short_so_he_starts_at_once() {
        // A short heading-like first sentence stands alone...
        let c = chunks("Where things stand. The server build went green a minute ago.");
        assert_eq!(c[0].text, "Where things stand.");
        assert_eq!(c[0].pause_ms, SENTENCE_PAUSE_MS);
        // ...and a long first sentence is cut at its first comma, with no
        // extra pause (it is the same sentence).
        let long = "The Godot session finished the refactor, and it wants your review on the pull \
                    request before it can merge anything else into the main branch today, boss.";
        let c = chunks(long);
        assert_eq!(c[0].text, "The Godot session finished the refactor,");
        assert_eq!(c[0].pause_ms, 0);
        assert!(c[1].text.starts_with("and it wants"));
        // Only the first: later sentences that long stay whole.
        let c = chunks(&format!("Right then, boss. {long}"));
        assert_eq!(c.len(), 2, "{c:?}");
    }

    #[test]
    fn long_sentences_are_cut_at_a_comma() {
        let long = format!(
            "{}, {}.",
            "word ".repeat(40).trim(),
            "more ".repeat(40).trim()
        );
        let c = chunks(&long);
        assert_eq!(c.len(), 2, "{c:?}");
        assert!(c[0].text.ends_with(','));
        assert!(c.iter().all(|c| c.text.len() <= MAX_CHUNK));
    }
}
