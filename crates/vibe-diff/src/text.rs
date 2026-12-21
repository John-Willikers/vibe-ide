//! Line splitting shared by the diff and the highlighter.

/// Byte ranges of one line in its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineRange {
    /// First byte of the line.
    pub start: usize,
    /// End of the line's content (before `\n` / `\r\n`).
    pub end: usize,
    /// End including the terminator (start of the next line).
    pub end_full: usize,
}

/// Split `text` into `\n`-terminated lines. A final line without a
/// terminator is still a line; an empty text has no lines. The content
/// range drops the `\n` and a `\r` right before it.
pub(crate) fn split_lines(text: &str) -> Vec<LineRange> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 32 + 1);
    let mut start = 0;
    while start < bytes.len() {
        let (end, end_full) = match memchr_nl(&bytes[start..]) {
            Some(i) => {
                let nl = start + i;
                let end = if nl > start && bytes[nl - 1] == b'\r' {
                    nl - 1
                } else {
                    nl
                };
                (end, nl + 1)
            }
            None => (bytes.len(), bytes.len()),
        };
        out.push(LineRange {
            start,
            end,
            end_full,
        });
        start = end_full;
    }
    out
}

fn memchr_nl(b: &[u8]) -> Option<usize> {
    b.iter().position(|&c| c == b'\n')
}

/// True if the text is non-empty and does not end with `\n`.
pub(crate) fn missing_newline(text: &str) -> bool {
    !text.is_empty() && !text.ends_with('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contents(t: &str) -> Vec<(&str, &str)> {
        split_lines(t)
            .iter()
            .map(|l| (&t[l.start..l.end], &t[l.start..l.end_full]))
            .collect()
    }

    #[test]
    fn splits_lines() {
        assert!(split_lines("").is_empty());
        assert_eq!(contents("a"), [("a", "a")]);
        assert_eq!(contents("a\n"), [("a", "a\n")]);
        assert_eq!(contents("a\r\nb"), [("a", "a\r\n"), ("b", "b")]);
        assert_eq!(contents("\n\n"), [("", "\n"), ("", "\n")]);
        assert!(missing_newline("a"));
        assert!(!missing_newline("a\n"));
        assert!(!missing_newline(""));
    }
}
