//! Keys for `key(combo)` and `type_text`: a combo ("ctrl+c", "alt+tab",
//! "enter", "win+d", "ctrl+shift+t", "f5") parsed into Windows
//! virtual-key codes from a fixed, validated set, and what each press
//! becomes as input [`Step`]s.

use super::Step;

pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_TAB: u16 = 0x09;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_DELETE: u16 = 0x2E;

/// A parsed key combination: modifiers held, one key pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// The key's virtual-key code.
    pub vk: u16,
    /// The key's name as written back ("enter", "c", "f5").
    pub key: String,
}

impl Combo {
    /// How it's written back: "ctrl+shift+t".
    pub fn text(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.alt {
            parts.push("alt");
        }
        if self.shift {
            parts.push("shift");
        }
        if self.win {
            parts.push("win");
        }
        parts.push(&self.key);
        parts.join("+")
    }

    fn mods(&self) -> Vec<u16> {
        let mut m = Vec::new();
        if self.ctrl {
            m.push(VK_CONTROL);
        }
        if self.alt {
            m.push(VK_MENU);
        }
        if self.shift {
            m.push(VK_SHIFT);
        }
        if self.win {
            m.push(VK_LWIN);
        }
        m
    }

    /// One press: the modifiers down, the key down and up, the modifiers
    /// up (the other way round).
    pub fn steps(&self) -> Vec<Step> {
        let mods = self.mods();
        let mut out: Vec<Step> = mods.iter().map(|m| Step::Key(*m, true)).collect();
        out.push(Step::Key(self.vk, true));
        out.push(Step::Key(self.vk, false));
        out.extend(mods.iter().rev().map(|m| Step::Key(*m, false)));
        out
    }

    /// It's an Enter (what sends a chat message, submits a form, runs a
    /// command): with any modifiers, and Ctrl+M / Ctrl+J (carriage return
    /// and line feed in terminals).
    pub fn is_enter(&self) -> bool {
        self.vk == VK_RETURN || (self.ctrl && matches!(self.key.as_str(), "m" | "j"))
    }

    /// Why this press is risky whatever the intent says: it closes a
    /// window or app (work may be lost), or deletes for good.
    pub fn risky(&self) -> Option<&'static str> {
        let k = self.key.as_str();
        if self.alt && !self.ctrl && k == "f4" {
            return Some("it closes the window (unsaved work may be lost)");
        }
        if self.ctrl && matches!(k, "w" | "q") {
            return Some("it closes a tab, window or app (unsaved work may be lost)");
        }
        if self.shift && self.vk == VK_DELETE {
            return Some("it deletes for good, past the Recycle Bin");
        }
        None
    }
}

/// A modifier's name.
fn modifier(name: &str) -> Option<u8> {
    Some(match name {
        "ctrl" | "control" | "ctl" => 0,
        "alt" | "option" => 1,
        "shift" => 2,
        "win" | "windows" | "super" | "meta" | "cmd" | "start" => 3,
        _ => return None,
    })
}

/// A key's virtual-key code and its canonical name.
fn key(name: &str) -> Option<(u16, &'static str)> {
    let k = name.trim();
    if k.chars().count() == 1 {
        let c = k.chars().next()?.to_ascii_lowercase();
        const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz0123456789";
        if let Some(i) = LETTERS.find(c) {
            let canon = &LETTERS[i..=i];
            return Some((c.to_ascii_uppercase() as u16, canon));
        }
        return Some(match c {
            '`' => (0xC0, "`"),
            '-' => (0xBD, "-"),
            '=' => (0xBB, "="),
            '[' => (0xDB, "["),
            ']' => (0xDD, "]"),
            ';' => (0xBA, ";"),
            '\'' => (0xDE, "'"),
            ',' => (0xBC, ","),
            '.' => (0xBE, "."),
            '/' => (0xBF, "/"),
            '\\' => (0xDC, "\\"),
            _ => return None,
        });
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&n)
    {
        const F: [&str; 24] = [
            "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "f13",
            "f14", "f15", "f16", "f17", "f18", "f19", "f20", "f21", "f22", "f23", "f24",
        ];
        return Some((0x70 + n - 1, F[usize::from(n - 1)]));
    }
    Some(match k {
        "enter" | "return" => (VK_RETURN, "enter"),
        "tab" => (VK_TAB, "tab"),
        "esc" | "escape" => (VK_ESCAPE, "escape"),
        "space" | "spacebar" => (0x20, "space"),
        "backspace" | "back" => (0x08, "backspace"),
        "delete" | "del" => (VK_DELETE, "delete"),
        "insert" | "ins" => (0x2D, "insert"),
        "home" => (0x24, "home"),
        "end" => (0x23, "end"),
        "pageup" | "pgup" | "page up" => (0x21, "pageup"),
        "pagedown" | "pgdn" | "page down" => (0x22, "pagedown"),
        "up" | "arrowup" | "up arrow" => (0x26, "up"),
        "down" | "arrowdown" | "down arrow" => (0x28, "down"),
        "left" | "arrowleft" | "left arrow" => (0x25, "left"),
        "right" | "arrowright" | "right arrow" => (0x27, "right"),
        "printscreen" | "prtsc" | "print screen" => (0x2C, "printscreen"),
        "menu" | "apps" | "contextmenu" => (0x5D, "menu"),
        "plus" => (0xBB, "="),
        "minus" => (0xBD, "-"),
        _ => return None,
    })
}

/// Parse `combo`: modifiers (ctrl, alt, shift, win) and one key, joined
/// by `+`. A lone modifier is that key ("win" opens Start). Ctrl+Alt+Del
/// is refused (Windows keeps it for itself anyway).
pub fn parse(combo: &str) -> Result<Combo, String> {
    let spec = combo.trim().to_lowercase();
    let bad = || {
        format!(
            "{combo:?} isn't a key combination I know: modifiers (ctrl, alt, shift, win) and one \
             key joined by +, like \"ctrl+c\", \"alt+tab\", \"enter\", \"win+d\", \"f5\"."
        )
    };
    if spec.is_empty() {
        return Err(bad());
    }
    // "ctrl++" / "ctrl+plus": a trailing '+' is the key.
    let parts: Vec<String> = if let Some(head) = spec.strip_suffix("++") {
        let mut p: Vec<String> = head.split('+').map(|s| s.trim().to_string()).collect();
        p.push("=".into());
        p
    } else {
        spec.split('+').map(|s| s.trim().to_string()).collect()
    };
    if parts.iter().any(String::is_empty) {
        return Err(bad());
    }
    let mut c = Combo {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        vk: 0,
        key: String::new(),
    };
    let (last, mods) = parts.split_last().ok_or_else(bad)?;
    for m in mods {
        match modifier(m) {
            Some(0) => c.ctrl = true,
            Some(1) => c.alt = true,
            Some(2) => c.shift = true,
            Some(3) => c.win = true,
            _ => return Err(bad()),
        }
    }
    match key(last) {
        Some((vk, name)) => {
            c.vk = vk;
            c.key = name.to_string();
        }
        // A lone modifier: that key itself ("win", "alt").
        None if mods.is_empty() => {
            let (vk, name) = match modifier(last) {
                Some(0) => (VK_CONTROL, "ctrl"),
                Some(1) => (VK_MENU, "alt"),
                Some(2) => (VK_SHIFT, "shift"),
                Some(3) => (VK_LWIN, "win"),
                _ => return Err(bad()),
            };
            c.vk = vk;
            c.key = name.to_string();
        }
        None => return Err(bad()),
    }
    if c.ctrl && c.alt && c.vk == VK_DELETE {
        return Err("Ctrl+Alt+Del is Windows' own: I can't press it.".into());
    }
    Ok(c)
}

/// How `type_text` types a line break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newlines {
    /// Shift+Enter: a new line in a chat box, without sending.
    ShiftEnter,
    /// Enter (only when asked: in a chat box it sends).
    Enter,
}

/// The steps typing `text` takes: every character as a Unicode key
/// press (UTF-16 units), line breaks as `newlines` says, tabs as Tab,
/// a short pause every few characters (fast input drops keys in some
/// apps).
pub fn text_steps(text: &str, newlines: Newlines) -> Vec<Step> {
    let mut out = Vec::new();
    let mut n = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue;
                }
                out.extend(newline(newlines));
            }
            '\n' | '\u{85}' | '\u{2028}' | '\u{2029}' => out.extend(newline(newlines)),
            '\t' => {
                out.push(Step::Key(VK_TAB, true));
                out.push(Step::Key(VK_TAB, false));
            }
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push(Step::Char(*unit));
                }
            }
        }
        n += 1;
        if n.is_multiple_of(16) {
            out.push(Step::Pause(15));
        }
    }
    out
}

fn newline(how: Newlines) -> Vec<Step> {
    match how {
        Newlines::Enter => vec![Step::Key(VK_RETURN, true), Step::Key(VK_RETURN, false)],
        Newlines::ShiftEnter => vec![
            Step::Key(VK_SHIFT, true),
            Step::Key(VK_RETURN, true),
            Step::Key(VK_RETURN, false),
            Step::Key(VK_SHIFT, false),
        ],
    }
}

/// The line breaks [`text_steps`] types as new lines.
const BREAKS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];

/// The text has a line break (a new line: Shift+Enter, or Enter when
/// asked).
pub fn has_newline(text: &str) -> bool {
    text.contains(BREAKS)
}

/// How many new lines typing `text` starts (`\r\n` is one).
pub fn newline_count(text: &str) -> usize {
    text.replace("\r\n", "\n").matches(BREAKS).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_parse() {
        let c = parse("ctrl+c").unwrap();
        assert!(c.ctrl && !c.alt && !c.shift && !c.win);
        assert_eq!((c.vk, c.key.as_str()), (b'C' as u16, "c"));
        assert_eq!(c.text(), "ctrl+c");
        let c = parse("Alt + Tab").unwrap();
        assert!(c.alt);
        assert_eq!(c.vk, VK_TAB);
        assert_eq!(parse("enter").unwrap().vk, VK_RETURN);
        assert_eq!(parse("Return").unwrap().key, "enter");
        let c = parse("win+d").unwrap();
        assert!(c.win);
        assert_eq!(c.vk, b'D' as u16);
        assert_eq!(parse("ctrl+shift+t").unwrap().text(), "ctrl+shift+t");
        assert_eq!(parse("F5").unwrap().vk, 0x74);
        assert_eq!(parse("f24").unwrap().key, "f24");
        assert_eq!(parse("esc").unwrap().key, "escape");
        assert_eq!(parse("page down").unwrap().vk, 0x22);
        assert_eq!(parse("ctrl++").unwrap().vk, 0xBB);
        assert_eq!(parse("ctrl+plus").unwrap().text(), "ctrl+=");
        // A lone modifier is that key.
        let c = parse("win").unwrap();
        assert!(!c.win);
        assert_eq!(c.vk, VK_LWIN);
        for bad in [
            "",
            "ctrl+",
            "+c",
            "hyper+c",
            "ctrl+banana",
            "ctrl+c+v",
            "f25",
            "shift+win+",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(
            parse("ctrl+alt+delete")
                .unwrap_err()
                .contains("Windows' own")
        );
    }

    #[test]
    fn a_press_holds_the_modifiers_around_the_key() {
        let c = parse("ctrl+shift+t").unwrap();
        assert_eq!(
            c.steps(),
            [
                Step::Key(VK_CONTROL, true),
                Step::Key(VK_SHIFT, true),
                Step::Key(b'T' as u16, true),
                Step::Key(b'T' as u16, false),
                Step::Key(VK_SHIFT, false),
                Step::Key(VK_CONTROL, false),
            ]
        );
    }

    #[test]
    fn closing_and_permanent_deletes_are_risky_whatever_the_intent() {
        assert!(parse("alt+f4").unwrap().risky().is_some());
        assert!(parse("ctrl+w").unwrap().risky().is_some());
        assert!(parse("shift+delete").unwrap().risky().is_some());
        assert!(parse("delete").unwrap().risky().is_none());
        assert!(parse("ctrl+c").unwrap().risky().is_none());
        assert!(parse("enter").unwrap().is_enter());
        assert!(parse("ctrl+m").unwrap().is_enter() && parse("ctrl+j").unwrap().is_enter());
        assert!(!parse("m").unwrap().is_enter());
    }

    #[test]
    fn typing_is_unicode_and_newlines_only_enter_when_asked() {
        let s = text_steps("hé\n😀", Newlines::ShiftEnter);
        assert_eq!(
            s,
            [
                Step::Char('h' as u16),
                Step::Char('é' as u16),
                Step::Key(VK_SHIFT, true),
                Step::Key(VK_RETURN, true),
                Step::Key(VK_RETURN, false),
                Step::Key(VK_SHIFT, false),
                Step::Char(0xD83D),
                Step::Char(0xDE00),
            ]
        );
        let s = text_steps("a\r\nb", Newlines::Enter);
        assert_eq!(
            s,
            [
                Step::Char('a' as u16),
                Step::Key(VK_RETURN, true),
                Step::Key(VK_RETURN, false),
                Step::Char('b' as u16),
            ]
        );
        // A pause every 16 characters.
        let long = text_steps(&"x".repeat(32), Newlines::ShiftEnter);
        assert_eq!(
            long.iter().filter(|s| matches!(s, Step::Pause(_))).count(),
            2
        );
        assert!(has_newline("a\nb") && !has_newline("ab"));
        // The other line breaks are new lines too.
        assert!(has_newline("a\u{2028}b") && has_newline("a\u{85}b"));
        assert_eq!(newline_count("a\r\nb\nc\u{2029}d"), 3);
        assert_eq!(
            text_steps("a\u{2028}b", Newlines::Enter),
            [
                Step::Char('a' as u16),
                Step::Key(VK_RETURN, true),
                Step::Key(VK_RETURN, false),
                Step::Char('b' as u16),
            ]
        );
    }
}
