//! Terminal settings read from the environment (until there is a settings
//! UI): `VIBE_TERM_SCROLLBACK` (lines of client-side scrollback). The font
//! settings live in [`super::font`].

/// Default lines of client-side scrollback.
pub const DEFAULT_SCROLLBACK: usize = 5_000;
/// Upper bound for `VIBE_TERM_SCROLLBACK` (memory grows with it).
pub const MAX_SCROLLBACK: usize = 100_000;

/// Scrollback lines from a `VIBE_TERM_SCROLLBACK` value: a number up to
/// [`MAX_SCROLLBACK`] (0 disables scrollback), else the default.
pub fn scrollback_from_env(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(DEFAULT_SCROLLBACK, |n| n.min(MAX_SCROLLBACK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollback_env() {
        assert_eq!(scrollback_from_env(None), 5_000);
        assert_eq!(scrollback_from_env(Some(" 20000 ")), 20_000);
        assert_eq!(scrollback_from_env(Some("0")), 0);
        assert_eq!(scrollback_from_env(Some("999999999")), MAX_SCROLLBACK);
        assert_eq!(scrollback_from_env(Some("lots")), 5_000);
        assert_eq!(scrollback_from_env(Some("-1")), 5_000);
    }
}
