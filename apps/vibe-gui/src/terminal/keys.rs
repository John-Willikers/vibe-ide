//! What a key press in the terminal does: a clipboard shortcut, bytes for
//! the PTY, or plain text left to the platform input handler (so IME and
//! dead keys work). Pure: works on gpui's keystroke fields, not its types.

use vibe_term::{Key, Modifiers, TermMode, TermModeSnapshot, encode_key};

/// Modifier state of a key press (gpui's `Modifiers`, flattened).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Cmd on macOS, Super/Win elsewhere.
    pub platform: bool,
}

/// The decision for one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    /// Copy the selection to the clipboard.
    Copy,
    /// Paste the clipboard (bracketed when the program enabled it).
    Paste,
    /// Send these bytes to the PTY.
    Send(Vec<u8>),
    /// Printable text: let the platform input handler deliver it (IME,
    /// compose and dead keys go through there).
    Text,
    /// Not for the terminal (e.g. an app shortcut); let it propagate.
    Ignore,
}

/// gpui key name → terminal key.
fn named_key(key: &str) -> Option<Key> {
    Some(match key {
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "escape" => Key::Escape,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "insert" => Key::Insert,
        "delete" => Key::Delete,
        "space" => Key::Char(' '),
        _ => {
            let n = key.strip_prefix('f')?.parse::<u8>().ok()?;
            if (1..=12).contains(&n) {
                Key::F(n)
            } else {
                return None;
            }
        }
    })
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    let c = it.next()?;
    it.next().is_none().then_some(c)
}

/// Decide what a key press does.
///
/// - `key`: gpui's key name ("a", "enter", "f5", "space", ...); for letters
///   it is lowercase even with Shift held.
/// - `key_char`: the text the key would type, if any (shift applied; `None`
///   for control keys).
pub fn decide(
    key: &str,
    key_char: Option<&str>,
    mods: KeyMods,
    mode: TermModeSnapshot,
    has_selection: bool,
) -> KeyAction {
    let letter = single_char(key).map(|c| c.to_ascii_lowercase());

    // ---- clipboard shortcuts ----
    // Ctrl+Shift+C / Cmd+Shift+C: copy. Plain Ctrl+C stays ^C.
    if (mods.ctrl || mods.platform) && mods.shift && !mods.alt && letter == Some('c') {
        return KeyAction::Copy;
    }
    if (mods.ctrl || mods.platform) && mods.shift && !mods.alt && letter == Some('v') {
        return KeyAction::Paste;
    }
    if mods.platform && !mods.ctrl && !mods.alt && !mods.shift {
        match letter {
            // Cmd+C copies when there is a selection; otherwise nothing.
            Some('c') if has_selection => return KeyAction::Copy,
            Some('v') => return KeyAction::Paste,
            _ => {}
        }
    }
    if key == "insert" && mods.shift && !mods.ctrl && !mods.alt && !mods.platform {
        return KeyAction::Paste;
    }
    if mods.platform {
        // Cmd/Super combinations are app shortcuts, never terminal input.
        return KeyAction::Ignore;
    }
    let report_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let tmods = Modifiers {
        shift: mods.shift,
        alt: mods.alt,
        ctrl: mods.ctrl,
        super_key: false,
    };

    if let Some(k) = named_key(key) {
        // Space types text unless modified (Ctrl+Space is NUL) or the
        // program wants every key encoded.
        if k == Key::Char(' ') && !mods.ctrl && !mods.alt && !report_all {
            return KeyAction::Text;
        }
        return encode_key(k, tmods, mode).map_or(KeyAction::Ignore, KeyAction::Send);
    }

    // Printable keys.
    let typed = key_char.and_then(single_char).filter(|c| !c.is_control());
    if !mods.ctrl && !mods.alt && !report_all {
        // Plain or shifted text (also multi-char compose results).
        return if key_char.is_some_and(|s| !s.is_empty()) {
            KeyAction::Text
        } else {
            KeyAction::Ignore
        };
    }
    // With Ctrl the layout's text is useless (often absent); use the key.
    let ch = if mods.ctrl {
        letter.or(typed)
    } else {
        typed.or(letter)
    };
    let Some(ch) = ch else {
        return KeyAction::Ignore;
    };
    // Shift+letter with Ctrl/Alt: report the uppercase letter like xterm.
    let ch = if mods.shift && ch.is_ascii_lowercase() && !mods.ctrl {
        ch.to_ascii_uppercase()
    } else {
        ch
    };
    encode_key(Key::Char(ch), tmods, mode).map_or(KeyAction::Ignore, KeyAction::Send)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: KeyMods = KeyMods {
        ctrl: false,
        alt: false,
        shift: false,
        platform: false,
    };
    fn m(ctrl: bool, alt: bool, shift: bool, platform: bool) -> KeyMods {
        KeyMods {
            ctrl,
            alt,
            shift,
            platform,
        }
    }
    fn legacy() -> TermModeSnapshot {
        TermModeSnapshot(TermMode::empty())
    }
    fn kitty() -> TermModeSnapshot {
        TermModeSnapshot(TermMode::DISAMBIGUATE_ESC_CODES)
    }
    fn d(key: &str, ch: Option<&str>, mods: KeyMods) -> KeyAction {
        decide(key, ch, mods, legacy(), false)
    }

    #[test]
    fn ctrl_c_is_interrupt_but_ctrl_shift_c_copies() {
        assert_eq!(
            d("c", None, m(true, false, false, false)),
            KeyAction::Send(vec![3])
        );
        assert_eq!(
            d("c", Some("C"), m(true, false, true, false)),
            KeyAction::Copy
        );
        assert_eq!(
            d("v", Some("V"), m(true, false, true, false)),
            KeyAction::Paste
        );
        assert_eq!(
            d("d", None, m(true, false, false, false)),
            KeyAction::Send(vec![4])
        );
    }

    #[test]
    fn cmd_shortcuts() {
        let cmd = m(false, false, false, true);
        assert_eq!(decide("c", Some("c"), cmd, legacy(), true), KeyAction::Copy);
        assert_eq!(
            decide("c", Some("c"), cmd, legacy(), false),
            KeyAction::Ignore,
            "Cmd+C without a selection does nothing (and is not ^C)"
        );
        assert_eq!(
            decide("v", Some("v"), cmd, legacy(), false),
            KeyAction::Paste
        );
        assert_eq!(
            decide("q", Some("q"), cmd, legacy(), false),
            KeyAction::Ignore
        );
        assert_eq!(
            d("insert", None, m(false, false, true, false)),
            KeyAction::Paste
        );
    }

    #[test]
    fn printable_text_goes_to_the_input_handler() {
        assert_eq!(d("a", Some("a"), NONE), KeyAction::Text);
        assert_eq!(
            d("a", Some("A"), m(false, false, true, false)),
            KeyAction::Text
        );
        assert_eq!(d("space", Some(" "), NONE), KeyAction::Text);
        assert_eq!(d("é", Some("é"), NONE), KeyAction::Text);
        // A dead key in progress produces no text.
        assert_eq!(d("dead_acute", None, NONE), KeyAction::Ignore);
    }

    #[test]
    fn report_all_keys_encodes_text_itself() {
        let mode =
            TermModeSnapshot(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC);
        assert_eq!(
            decide("a", Some("a"), NONE, mode, false),
            KeyAction::Send(b"\x1b[97u".to_vec())
        );
    }

    #[test]
    fn named_keys_encode() {
        assert_eq!(d("enter", None, NONE), KeyAction::Send(b"\r".to_vec()));
        assert_eq!(d("backspace", None, NONE), KeyAction::Send(vec![0x7f]));
        assert_eq!(d("tab", None, NONE), KeyAction::Send(b"\t".to_vec()));
        assert_eq!(
            d("tab", None, m(false, false, true, false)),
            KeyAction::Send(b"\x1b[Z".to_vec())
        );
        assert_eq!(d("up", None, NONE), KeyAction::Send(b"\x1b[A".to_vec()));
        assert_eq!(d("f5", None, NONE), KeyAction::Send(b"\x1b[15~".to_vec()));
        assert_eq!(d("f13", None, NONE), KeyAction::Ignore);
        assert_eq!(
            d("space", Some(" "), m(true, false, false, false)),
            KeyAction::Send(vec![0])
        );
        assert_eq!(d("capslock", None, NONE), KeyAction::Ignore);
    }

    #[test]
    fn shift_enter_uses_kitty_when_enabled() {
        let shift = m(false, false, true, false);
        assert_eq!(d("enter", None, shift), KeyAction::Send(b"\r".to_vec()));
        assert_eq!(
            decide("enter", None, shift, kitty(), false),
            KeyAction::Send(b"\x1b[13;2u".to_vec())
        );
    }

    #[test]
    fn alt_and_ctrl_combinations() {
        assert_eq!(
            d("b", Some("b"), m(false, true, false, false)),
            KeyAction::Send(b"\x1bb".to_vec())
        );
        assert_eq!(
            d("b", Some("B"), m(false, true, true, false)),
            KeyAction::Send(b"\x1bB".to_vec())
        );
        assert_eq!(
            d("[", None, m(true, false, false, false)),
            KeyAction::Send(vec![0x1b])
        );
        // Kitty disambiguate turns Ctrl+C into CSI u (Claude Code wants it).
        assert_eq!(
            decide("c", None, m(true, false, false, false), kitty(), false),
            KeyAction::Send(b"\x1b[99;5u".to_vec())
        );
    }
}
