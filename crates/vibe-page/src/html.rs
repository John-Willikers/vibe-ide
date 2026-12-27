//! A small, forgiving HTML tokenizer: enough to find tags and their
//! attributes and to walk text. It never fails; anything it can't read as
//! markup is text. Full parsing (for sanitizing) is ammonia's job; this runs
//! before it (finding fragments, renaming unknown `v-*` tags) or after it
//! (text previews of already-clean markup).

/// One piece of markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token<'a> {
    /// `<name attr="value" …>`; names are lower-cased, values are raw
    /// (entities not decoded), and bare attributes have an empty value.
    Start {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
        raw: &'a str,
    },
    /// `</name>`.
    End { name: String, raw: &'a str },
    /// Text between tags, raw.
    Text(&'a str),
    /// `<!-- … -->`, `<!DOCTYPE …>`, `<? … >` and the like.
    Other(&'a str),
}

impl Token<'_> {
    /// The source text of this token.
    pub fn raw(&self) -> &str {
        match self {
            Token::Start { raw, .. } | Token::End { raw, .. } => raw,
            Token::Text(raw) | Token::Other(raw) => raw,
        }
    }
}

/// Elements whose content is raw text, not markup.
const RAW_TEXT: &[&str] = &[
    "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
];

/// Splits `src` into tokens. Concatenating every token's [`Token::raw`]
/// gives back `src`.
pub fn tokenize(src: &str) -> Vec<Token<'_>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut text_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some((token, end)) = markup_at(src, i) else {
            i += 1;
            continue;
        };
        if text_start < i {
            out.push(Token::Text(&src[text_start..i]));
        }
        let raw_text = match &token {
            Token::Start {
                name, self_closing, ..
            } if !self_closing && RAW_TEXT.contains(&name.as_str()) => Some(name.clone()),
            _ => None,
        };
        out.push(token);
        i = end;
        text_start = end;
        if let Some(name) = raw_text {
            // Everything up to the matching end tag is text.
            let close = find_ci(src, i, &format!("</{name}")).unwrap_or(src.len());
            if close > i {
                out.push(Token::Text(&src[i..close]));
            }
            i = close;
            text_start = close;
        }
    }
    if text_start < src.len() {
        out.push(Token::Text(&src[text_start..]));
    }
    out
}

/// Reads the tag, comment or declaration starting at `src[at] == '<'`.
fn markup_at(src: &str, at: usize) -> Option<(Token<'_>, usize)> {
    let rest = &src[at..];
    let b = rest.as_bytes();
    let next = *b.get(1)?;
    if let Some(comment) = rest.strip_prefix("<!--") {
        let end = comment.find("-->").map_or(src.len(), |p| at + 4 + p + 3);
        return Some((Token::Other(&src[at..end]), end));
    }
    if next == b'!' || next == b'?' {
        let end = rest.find('>').map_or(src.len(), |p| at + p + 1);
        return Some((Token::Other(&src[at..end]), end));
    }
    if next == b'/' {
        if !b.get(2)?.is_ascii_alphabetic() {
            return None;
        }
        let name_end = 2 + name_len(&rest[2..]);
        let end = rest.find('>').map_or(src.len(), |p| at + p + 1);
        return Some((
            Token::End {
                name: rest[2..name_end].to_ascii_lowercase(),
                raw: &src[at..end],
            },
            end,
        ));
    }
    if !next.is_ascii_alphabetic() {
        return None;
    }
    let name_end = 1 + name_len(&rest[1..]);
    let name = rest[1..name_end].to_ascii_lowercase();
    let (attrs, self_closing, len) = attributes(&rest[name_end..]);
    let end = at + name_end + len;
    Some((
        Token::Start {
            name,
            attrs,
            self_closing,
            raw: &src[at..end],
        },
        end,
    ))
}

fn name_len(s: &str) -> usize {
    s.find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
        .unwrap_or(s.len())
}

/// Parses attributes up to and including the closing `>`. Returns them,
/// whether the tag ended in `/>`, and the length read.
fn attributes(s: &str) -> (Vec<(String, String)>, bool, usize) {
    let b = s.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    let mut self_closing = false;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            return (attrs, self_closing, i);
        }
        match b[i] {
            b'>' => return (attrs, self_closing, i + 1),
            b'/' => {
                self_closing = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        self_closing = false;
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        if i == start {
            // A stray `=`: skip it.
            i += 1;
            continue;
        }
        let name = s[start..i].to_ascii_lowercase();
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut value = String::new();
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                let quote = b[j];
                let vstart = j + 1;
                let vend = s[vstart..]
                    .find(quote as char)
                    .map_or(s.len(), |p| vstart + p);
                value = s[vstart..vend].to_string();
                j = (vend + 1).min(s.len());
            } else {
                let vstart = j;
                while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                    j += 1;
                }
                value = s[vstart..j].to_string();
            }
            i = j;
        }
        attrs.push((name, value));
    }
}

/// Byte offset of the first case-insensitive match of `needle` (ASCII) in
/// `hay[from..]`.
pub fn find_ci(hay: &str, from: usize, needle: &str) -> Option<usize> {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (from..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Decodes the common entities and numeric references.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest[1..].find(';').map(|e| e + 1).filter(|&e| e <= 12);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "middot" => Some('·'),
                "times" => Some('×'),
                "minus" => Some('−'),
                _ => {
                    let num = name.strip_prefix('#')?;
                    let code = match num.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => num.parse().ok()?,
                    };
                    char::from_u32(code)
                }
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Escapes text for an attribute value or element content.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_reads_attributes() {
        let src = r#"a < b <p class="x y" data-filter id=one>hi<br/></P><!-- c --><v-callout tone='ok' title="Hi > there">t</v-callout>"#;
        let tokens = tokenize(src);
        let joined: String = tokens.iter().map(Token::raw).collect();
        assert_eq!(joined, src);
        let Token::Start { name, attrs, .. } = &tokens[1] else {
            panic!("{tokens:?}")
        };
        assert_eq!(name, "p");
        assert_eq!(
            attrs,
            &[
                ("class".into(), "x y".into()),
                ("data-filter".into(), String::new()),
                ("id".into(), "one".into())
            ]
        );
        assert!(
            matches!(&tokens[3], Token::Start { name, self_closing: true, .. } if name == "br")
        );
        assert!(matches!(&tokens[4], Token::End { name, .. } if name == "p"));
        assert!(matches!(&tokens[6], Token::Start { attrs, .. } if attrs[1].1 == "Hi > there"));
    }

    #[test]
    fn script_content_is_text() {
        let tokens = tokenize("<script>if (a<b) x='<p>'</script>after");
        assert!(matches!(&tokens[1], Token::Text(t) if t.contains("<p>")));
        assert!(matches!(&tokens[2], Token::End { name, .. } if name == "script"));
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_entities("a &amp; b &lt;&#x41;&#66;&bogus; &"),
            "a & b <AB&bogus; &"
        );
    }
}
