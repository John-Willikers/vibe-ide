//! Shell quoting: POSIX for the commands run by the container's `sh -c`
//! (and host targets on unix), `cmd.exe` for host targets on Windows.

use serde::{Deserialize, Serialize};

/// `s` as one POSIX shell word: unchanged when it is plainly safe,
/// single-quoted otherwise (`'` written as `'\''`).
pub fn quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'=' | b'@' | b'+' | b','
                )
        });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The shell a command line is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    /// `/bin/sh -c` (containers; host targets on Linux and macOS).
    Posix,
    /// `cmd.exe /d /v:off /s /c` (host targets on Windows).
    Cmd,
}

impl Shell {
    /// The shell host targets use on this machine.
    pub fn host() -> Self {
        if cfg!(windows) {
            Shell::Cmd
        } else {
            Shell::Posix
        }
    }

    /// `s` as one word of this shell. `cmd.exe` has no escape for `"` or
    /// line breaks inside a quoted word, so those are refused.
    pub fn quote(self, s: &str) -> Result<String, String> {
        match self {
            Shell::Posix => Ok(quote(s)),
            Shell::Cmd => cmd_quote(s),
        }
    }
}

/// `s` as one `cmd.exe` word: bare when plainly safe, else in double
/// quotes. Trailing backslashes are doubled so the program's own argument
/// parsing (MSVC rules) doesn't read `\"` as a literal quote.
///
/// `%` is refused too: cmd.exe expands `%VAR%` before it parses quotes, so
/// a value with `%` would be changed, and a variable holding `"` could
/// break out of the quotes. `,`, `;` and `=` (argument separators for
/// cmd's built-ins) are quoted.
fn cmd_quote(s: &str) -> Result<String, String> {
    if s.contains(['"', '%', '\n', '\r', '\0']) {
        return Err(format!(
            "{s:?} can't be passed to cmd.exe (it has a double quote, a '%' or a line break)"
        ));
    }
    let safe = !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'/' | b'\\' | b':' | b'@' | b'+')
        });
    if safe {
        return Ok(s.to_string());
    }
    let trailing = s.len() - s.trim_end_matches('\\').len();
    Ok(format!("\"{s}{}\"", "\\".repeat(trailing)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_stay_bare() {
        assert_eq!(quote("rust:bookworm"), "rust:bookworm");
        assert_eq!(quote("/home/u/x-1.2"), "/home/u/x-1.2");
    }

    #[test]
    fn everything_else_is_single_quoted() {
        assert_eq!(quote(""), "''");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn cmd_words() {
        let q = |s| Shell::Cmd.quote(s);
        assert_eq!(q(r"C:\Unity\Editor.exe").unwrap(), r"C:\Unity\Editor.exe");
        assert_eq!(
            q(r"C:\Users\John Doe\game").unwrap(),
            r#""C:\Users\John Doe\game""#
        );
        assert_eq!(q(r"C:\My Dir\").unwrap(), r#""C:\My Dir\\""#);
        assert_eq!(q("a&b").unwrap(), "\"a&b\"");
        assert_eq!(q("").unwrap(), "\"\"");
        assert!(q("say \"hi\"").is_err());
        assert!(q("a\nb").is_err());
        // cmd.exe expands %VAR% even inside quotes.
        assert!(q("100%").is_err());
        assert!(q(r"C:\%TEMP%\x").is_err());
        // Separators for cmd's built-ins are quoted.
        assert_eq!(q("a,b").unwrap(), "\"a,b\"");
        assert_eq!(q("a;b").unwrap(), "\"a;b\"");
        assert_eq!(q("a=b").unwrap(), "\"a=b\"");
        assert_eq!(Shell::Posix.quote("a b").unwrap(), "'a b'");
    }
}
