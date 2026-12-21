//! Encoding of user input (keys, paste, mouse, focus) into bytes for the PTY.
//!
//! All functions are pure: they take the terminal's current modes
//! ([`TermModeSnapshot`]) and return the bytes to send, or `None` when the
//! input produces nothing for the program (the GUI may then handle it, e.g.
//! scroll the scrollback for an unreported wheel event).
//!
//! Conventions follow xterm (legacy encoding, `CSI 1;<mods>X` modifier
//! parameters, X10/SGR mouse) and the kitty keyboard protocol
//! (`CSI <code>;<mods>u`) as implemented by alacritty.
//!
//! Only key presses are encoded: no key-release or repeat events are ever
//! produced, even when the program requests kitty event types.

use std::fmt::Write as _;

use alacritty_terminal::term::TermMode;

/// Copy of the terminal modes relevant to input encoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TermModeSnapshot(pub TermMode);

impl From<TermMode> for TermModeSnapshot {
    fn from(m: TermMode) -> Self {
        TermModeSnapshot(m)
    }
}

impl TermModeSnapshot {
    pub fn contains(&self, m: TermMode) -> bool {
        self.0.contains(m)
    }
    fn any(&self, m: TermMode) -> bool {
        self.0.intersects(m)
    }
}

/// Keyboard modifiers held during an input event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// Cmd on macOS, Win/Super elsewhere.
    pub super_key: bool,
}

impl Modifiers {
    pub const NONE: Modifiers = Modifiers {
        shift: false,
        alt: false,
        ctrl: false,
        super_key: false,
    };
    pub const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..Self::NONE
    };
    pub const ALT: Modifiers = Modifiers {
        alt: true,
        ..Self::NONE
    };
    pub const CTRL: Modifiers = Modifiers {
        ctrl: true,
        ..Self::NONE
    };
    pub const SUPER: Modifiers = Modifiers {
        super_key: true,
        ..Self::NONE
    };

    pub fn is_empty(&self) -> bool {
        *self == Self::NONE
    }

    /// Union of two modifier sets.
    pub fn with(self, o: Modifiers) -> Modifiers {
        Modifiers {
            shift: self.shift || o.shift,
            alt: self.alt || o.alt,
            ctrl: self.ctrl || o.ctrl,
            super_key: self.super_key || o.super_key,
        }
    }

    /// xterm / kitty modifier parameter: 1 + shift(1) + alt(2) + ctrl(4) + super(8).
    pub fn param(&self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8 + 8 * self.super_key as u8
    }
}

/// A logical key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A printable character as produced by the keyboard layout (shift
    /// already applied, e.g. `'A'` for Shift+a). Space is `Char(' ')`.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// Function key F1..=F12.
    F(u8),
}

const ESC: u8 = 0x1b;

fn csi_u(code: u32, alternate: Option<u32>, mods: Modifiers) -> Vec<u8> {
    let mut s = format!("\x1b[{code}");
    if let Some(alt) = alternate {
        let _ = write!(s, ":{alt}");
    }
    if mods.param() > 1 {
        let _ = write!(s, ";{}", mods.param());
    }
    s.push('u');
    s.into_bytes()
}

/// `CSI 1;<m>X` with modifiers, else `SS3 X` (application mode) or `CSI X`.
fn cursor_like(final_byte: char, mods: Modifiers, ss3: bool) -> Vec<u8> {
    if mods.param() > 1 {
        format!("\x1b[1;{}{final_byte}", mods.param()).into_bytes()
    } else if ss3 {
        format!("\x1bO{final_byte}").into_bytes()
    } else {
        format!("\x1b[{final_byte}").into_bytes()
    }
}

/// `CSI <n>~` / `CSI <n>;<m>~`.
fn tilde(n: u8, mods: Modifiers) -> Vec<u8> {
    if mods.param() > 1 {
        format!("\x1b[{n};{}~", mods.param()).into_bytes()
    } else {
        format!("\x1b[{n}~").into_bytes()
    }
}

/// Legacy control byte for Ctrl+`c`, if any.
fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' | 'A'..='Z' => (c as u8) & 0x1f,
        '@' | ' ' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' | '~' => 0x1e,
        '_' | '-' | '7' | '/' => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// Encode a key press. Returns `None` if the key produces no input (e.g.
/// Super-modified text, which the GUI should treat as a shortcut).
pub fn encode_key(key: Key, mods: Modifiers, mode: TermModeSnapshot) -> Option<Vec<u8>> {
    let report_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let disambiguate = mode.contains(TermMode::DISAMBIGUATE_ESC_CODES);
    let kitty = report_all || disambiguate;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    let out = match key {
        Key::Char(c) => {
            if c.is_control() {
                // Not a printable key; pass through raw.
                let mut b = [0u8; 4];
                return Some(c.encode_utf8(&mut b).as_bytes().to_vec());
            }
            // Kitty: with disambiguate, keys with modifiers other than a
            // plain Shift become CSI u; with report-all, every key does.
            let textual = !(mods.ctrl || mods.alt || mods.super_key);
            if report_all || (disambiguate && !textual) {
                let code = c.to_lowercase().next().unwrap_or(c);
                let mut m = mods;
                // Shift is only reported for keys where it changes a
                // letter; for symbols the shifted char is the key code.
                // Approximation: kitty wants the unshifted key (Shift+1 ->
                // code '1'), but without the keyboard layout we cannot map
                // '!' back to '1', so we send code '!' without Shift.
                if !c.is_alphabetic() {
                    m.shift = false;
                }
                let alternate =
                    (mode.contains(TermMode::REPORT_ALTERNATE_KEYS) && m.shift && code != c)
                        .then_some(c as u32);
                return Some(csi_u(code as u32, alternate, m));
            }
            if mods.super_key {
                return None;
            }
            let mut out = Vec::with_capacity(5);
            if mods.alt {
                out.push(ESC);
            }
            match ctrl_byte(c).filter(|_| mods.ctrl) {
                Some(b) => out.push(b),
                None => {
                    let mut b = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                }
            }
            out
        }
        Key::Enter | Key::Tab | Key::Backspace | Key::Escape => {
            let code = match key {
                Key::Enter => 13,
                Key::Tab => 9,
                Key::Backspace => 127,
                _ => 27,
            };
            if report_all || (disambiguate && (key == Key::Escape || !mods.is_empty())) {
                return Some(csi_u(code, None, mods));
            }
            if mods.super_key {
                return None;
            }
            let mut out = Vec::with_capacity(4);
            if mods.alt {
                out.push(ESC);
            }
            match key {
                Key::Enter => out.push(b'\r'),
                Key::Tab if mods.shift => out.extend_from_slice(b"\x1b[Z"),
                Key::Tab => out.push(b'\t'),
                Key::Backspace if mods.ctrl => out.push(0x08),
                Key::Backspace => out.push(0x7f),
                _ => out.push(ESC),
            }
            out
        }
        Key::Up => cursor_like('A', mods, app_cursor),
        Key::Down => cursor_like('B', mods, app_cursor),
        Key::Right => cursor_like('C', mods, app_cursor),
        Key::Left => cursor_like('D', mods, app_cursor),
        Key::Home => cursor_like('H', mods, app_cursor),
        Key::End => cursor_like('F', mods, app_cursor),
        Key::Insert => tilde(2, mods),
        Key::Delete => tilde(3, mods),
        Key::PageUp => tilde(5, mods),
        Key::PageDown => tilde(6, mods),
        // Kitty moved F3 to CSI 13~ (CSI R clashes with cursor reports).
        Key::F(3) if kitty => tilde(13, mods),
        Key::F(n @ 1..=4) => cursor_like(['P', 'Q', 'R', 'S'][n as usize - 1], mods, true),
        Key::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5], mods),
        Key::F(_) => return None,
    };
    Some(out)
}

/// Encode pasted text. With bracketed paste the text is wrapped in
/// `ESC[200~ … ESC[201~` (any embedded end marker is removed so the paste
/// cannot terminate early); otherwise newlines become carriage returns.
pub fn encode_paste(text: &str, mode: TermModeSnapshot) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut body = text.to_owned();
        // Loop: removing one marker may join two halves into a new one.
        while body.contains("\x1b[201~") || body.contains("\x1b[200~") {
            body = body.replace("\x1b[201~", "").replace("\x1b[200~", "");
        }
        let mut out = Vec::with_capacity(body.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(body.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Encode a focus change; `None` unless the program enabled focus reports.
pub fn encode_focus(focused: bool, mode: TermModeSnapshot) -> Option<Vec<u8>> {
    mode.contains(TermMode::FOCUS_IN_OUT).then(|| {
        if focused {
            b"\x1b[I".to_vec()
        } else {
            b"\x1b[O".to_vec()
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEventKind {
    Press,
    Release,
    /// Pointer moved to a new cell; `button` is the held button or `None`.
    Move,
    /// One wheel notch; `button` is `WheelUp` or `WheelDown`.
    Wheel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    /// No button (plain motion).
    None,
    WheelUp,
    WheelDown,
}

/// A mouse event at a viewport cell (0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseEventKind,
    pub button: MouseButton,
    pub col: usize,
    pub row: usize,
    pub mods: Modifiers,
}

/// Encode a mouse event for the program.
///
/// Returns `None` when the program did not request this kind of report;
/// for an unreported wheel event the GUI should scroll the scrollback. On
/// the alternate screen with alternate-scroll mode (1007), an unreported
/// wheel notch becomes an Up/Down arrow key.
pub fn encode_mouse(ev: MouseEvent, mode: TermModeSnapshot) -> Option<Vec<u8>> {
    if !mode.any(TermMode::MOUSE_MODE) {
        if ev.kind == MouseEventKind::Wheel
            && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        {
            let ss3 = mode.contains(TermMode::APP_CURSOR);
            return match ev.button {
                MouseButton::WheelUp => Some(cursor_like('A', Modifiers::NONE, ss3)),
                MouseButton::WheelDown => Some(cursor_like('B', Modifiers::NONE, ss3)),
                _ => None,
            };
        }
        return None;
    }

    let base: u8 = match ev.button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
        MouseButton::WheelUp => 64,
        MouseButton::WheelDown => 65,
    };
    let mut code = match ev.kind {
        MouseEventKind::Press | MouseEventKind::Release => {
            if base >= 3 {
                return None;
            }
            base
        }
        MouseEventKind::Move => {
            let held = ev.button != MouseButton::None;
            let wanted = mode.contains(TermMode::MOUSE_MOTION)
                || (held && mode.contains(TermMode::MOUSE_DRAG));
            if !wanted || base >= 64 {
                return None;
            }
            base + 32
        }
        MouseEventKind::Wheel => {
            if base < 64 {
                return None;
            }
            base
        }
    };
    if ev.mods.shift {
        code += 4;
    }
    if ev.mods.alt {
        code += 8;
    }
    if ev.mods.ctrl {
        code += 16;
    }
    let (x, y) = (ev.col + 1, ev.row + 1);

    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if ev.kind == MouseEventKind::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes());
    }

    // X10 / UTF-8 encoding: releases do not say which button was released.
    if ev.kind == MouseEventKind::Release {
        code = (code & !0b11) | 3;
    }
    let mut out = b"\x1b[M".to_vec();
    out.push(32 + code);
    if mode.contains(TermMode::UTF8_MOUSE) {
        for v in [x, y] {
            let c = char::from_u32(32 + v as u32).filter(|_| v <= 2015)?;
            let mut b = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        }
    } else {
        if x > 223 || y > 223 {
            return None; // not representable
        }
        out.push(32 + x as u8);
        out.push(32 + y as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(f: TermMode) -> TermModeSnapshot {
        TermModeSnapshot(f)
    }
    const LEGACY: TermModeSnapshot = TermModeSnapshot(TermMode::NONE);
    fn key(k: Key, mods: Modifiers) -> Vec<u8> {
        encode_key(k, mods, LEGACY).expect("some bytes")
    }
    fn ctrl_alt() -> Modifiers {
        Modifiers::CTRL.with(Modifiers::ALT)
    }

    // ---------- legacy keys ----------

    #[test]
    fn printable_chars() {
        assert_eq!(key(Key::Char('a'), Modifiers::NONE), b"a");
        assert_eq!(key(Key::Char('A'), Modifiers::SHIFT), b"A");
        assert_eq!(key(Key::Char('é'), Modifiers::NONE), "é".as_bytes());
        assert_eq!(key(Key::Char(' '), Modifiers::NONE), b" ");
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key(Key::Char('b'), Modifiers::ALT), b"\x1bb");
        assert_eq!(
            key(Key::Char('B'), Modifiers::ALT.with(Modifiers::SHIFT)),
            b"\x1bB"
        );
        assert_eq!(key(Key::Char('é'), Modifiers::ALT), "\x1bé".as_bytes());
    }

    #[test]
    fn ctrl_letters_are_control_codes() {
        assert_eq!(key(Key::Char('a'), Modifiers::CTRL), [0x01]);
        assert_eq!(key(Key::Char('c'), Modifiers::CTRL), [0x03]);
        assert_eq!(key(Key::Char('z'), Modifiers::CTRL), [0x1a]);
        assert_eq!(
            key(Key::Char('C'), Modifiers::CTRL.with(Modifiers::SHIFT)),
            [0x03]
        );
        assert_eq!(key(Key::Char('c'), ctrl_alt()), b"\x1b\x03");
    }

    #[test]
    fn ctrl_symbols() {
        assert_eq!(key(Key::Char(' '), Modifiers::CTRL), [0x00]);
        assert_eq!(key(Key::Char('@'), Modifiers::CTRL), [0x00]);
        assert_eq!(key(Key::Char('['), Modifiers::CTRL), [0x1b]);
        assert_eq!(key(Key::Char('\\'), Modifiers::CTRL), [0x1c]);
        assert_eq!(key(Key::Char(']'), Modifiers::CTRL), [0x1d]);
        assert_eq!(key(Key::Char('^'), Modifiers::CTRL), [0x1e]);
        assert_eq!(key(Key::Char('_'), Modifiers::CTRL), [0x1f]);
        assert_eq!(key(Key::Char('/'), Modifiers::CTRL), [0x1f]);
        assert_eq!(key(Key::Char('?'), Modifiers::CTRL), [0x7f]);
        // No control code: plain char.
        assert_eq!(key(Key::Char('1'), Modifiers::CTRL), b"1");
    }

    #[test]
    fn super_text_is_a_shortcut() {
        assert_eq!(encode_key(Key::Char('c'), Modifiers::SUPER, LEGACY), None);
    }

    #[test]
    fn enter_tab_escape() {
        assert_eq!(key(Key::Enter, Modifiers::NONE), b"\r");
        assert_eq!(key(Key::Enter, Modifiers::SHIFT), b"\r");
        assert_eq!(key(Key::Enter, Modifiers::ALT), b"\x1b\r");
        assert_eq!(key(Key::Tab, Modifiers::NONE), b"\t");
        assert_eq!(key(Key::Tab, Modifiers::SHIFT), b"\x1b[Z");
        assert_eq!(key(Key::Escape, Modifiers::NONE), b"\x1b");
        assert_eq!(key(Key::Escape, Modifiers::ALT), b"\x1b\x1b");
    }

    #[test]
    fn backspace() {
        assert_eq!(key(Key::Backspace, Modifiers::NONE), b"\x7f");
        assert_eq!(key(Key::Backspace, Modifiers::SHIFT), b"\x7f");
        assert_eq!(key(Key::Backspace, Modifiers::CTRL), b"\x08");
        assert_eq!(key(Key::Backspace, Modifiers::ALT), b"\x1b\x7f");
        assert_eq!(key(Key::Backspace, ctrl_alt()), b"\x1b\x08");
    }

    #[test]
    fn arrows_normal_and_app_cursor() {
        assert_eq!(key(Key::Up, Modifiers::NONE), b"\x1b[A");
        assert_eq!(key(Key::Down, Modifiers::NONE), b"\x1b[B");
        assert_eq!(key(Key::Right, Modifiers::NONE), b"\x1b[C");
        assert_eq!(key(Key::Left, Modifiers::NONE), b"\x1b[D");
        let app = m(TermMode::APP_CURSOR);
        assert_eq!(
            encode_key(Key::Up, Modifiers::NONE, app).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            encode_key(Key::Left, Modifiers::NONE, app).unwrap(),
            b"\x1bOD"
        );
        assert_eq!(
            encode_key(Key::Home, Modifiers::NONE, app).unwrap(),
            b"\x1bOH"
        );
        // Modifiers always use the CSI form, even in application mode.
        assert_eq!(
            encode_key(Key::Up, Modifiers::CTRL, app).unwrap(),
            b"\x1b[1;5A"
        );
    }

    #[test]
    fn arrow_modifier_params() {
        assert_eq!(key(Key::Up, Modifiers::SHIFT), b"\x1b[1;2A");
        assert_eq!(key(Key::Up, Modifiers::ALT), b"\x1b[1;3A");
        assert_eq!(
            key(Key::Up, Modifiers::ALT.with(Modifiers::SHIFT)),
            b"\x1b[1;4A"
        );
        assert_eq!(key(Key::Right, Modifiers::CTRL), b"\x1b[1;5C");
        assert_eq!(
            key(Key::Left, Modifiers::CTRL.with(Modifiers::SHIFT)),
            b"\x1b[1;6D"
        );
        assert_eq!(key(Key::Down, ctrl_alt()), b"\x1b[1;7B");
        assert_eq!(key(Key::Up, Modifiers::SUPER), b"\x1b[1;9A");
    }

    #[test]
    fn home_end() {
        assert_eq!(key(Key::Home, Modifiers::NONE), b"\x1b[H");
        assert_eq!(key(Key::End, Modifiers::NONE), b"\x1b[F");
        assert_eq!(key(Key::End, Modifiers::CTRL), b"\x1b[1;5F");
    }

    #[test]
    fn tilde_keys() {
        assert_eq!(key(Key::Insert, Modifiers::NONE), b"\x1b[2~");
        assert_eq!(key(Key::Delete, Modifiers::NONE), b"\x1b[3~");
        assert_eq!(key(Key::PageUp, Modifiers::NONE), b"\x1b[5~");
        assert_eq!(key(Key::PageDown, Modifiers::NONE), b"\x1b[6~");
        assert_eq!(key(Key::Delete, Modifiers::CTRL), b"\x1b[3;5~");
        assert_eq!(key(Key::PageUp, Modifiers::SHIFT), b"\x1b[5;2~");
    }

    #[test]
    fn function_keys() {
        assert_eq!(key(Key::F(1), Modifiers::NONE), b"\x1bOP");
        assert_eq!(key(Key::F(2), Modifiers::NONE), b"\x1bOQ");
        assert_eq!(key(Key::F(3), Modifiers::NONE), b"\x1bOR");
        assert_eq!(key(Key::F(4), Modifiers::NONE), b"\x1bOS");
        assert_eq!(key(Key::F(1), Modifiers::SHIFT), b"\x1b[1;2P");
        assert_eq!(key(Key::F(4), Modifiers::CTRL), b"\x1b[1;5S");
        assert_eq!(key(Key::F(5), Modifiers::NONE), b"\x1b[15~");
        assert_eq!(key(Key::F(6), Modifiers::NONE), b"\x1b[17~");
        assert_eq!(key(Key::F(7), Modifiers::NONE), b"\x1b[18~");
        assert_eq!(key(Key::F(8), Modifiers::NONE), b"\x1b[19~");
        assert_eq!(key(Key::F(9), Modifiers::NONE), b"\x1b[20~");
        assert_eq!(key(Key::F(10), Modifiers::NONE), b"\x1b[21~");
        assert_eq!(key(Key::F(11), Modifiers::NONE), b"\x1b[23~");
        assert_eq!(key(Key::F(12), Modifiers::NONE), b"\x1b[24~");
        assert_eq!(key(Key::F(12), Modifiers::CTRL), b"\x1b[24;5~");
        assert_eq!(encode_key(Key::F(13), Modifiers::NONE, LEGACY), None);
    }

    // ---------- kitty keyboard protocol ----------

    const DISAMBIG: TermModeSnapshot = TermModeSnapshot(TermMode::DISAMBIGUATE_ESC_CODES);
    fn kitty(k: Key, mods: Modifiers, mode: TermModeSnapshot) -> Vec<u8> {
        encode_key(k, mods, mode).expect("some bytes")
    }

    #[test]
    fn kitty_disambiguate_keeps_plain_keys_legacy() {
        assert_eq!(kitty(Key::Char('a'), Modifiers::NONE, DISAMBIG), b"a");
        assert_eq!(kitty(Key::Char('A'), Modifiers::SHIFT, DISAMBIG), b"A");
        assert_eq!(kitty(Key::Enter, Modifiers::NONE, DISAMBIG), b"\r");
        assert_eq!(kitty(Key::Tab, Modifiers::NONE, DISAMBIG), b"\t");
        assert_eq!(kitty(Key::Backspace, Modifiers::NONE, DISAMBIG), b"\x7f");
    }

    #[test]
    fn kitty_disambiguate_escape_and_modified_keys() {
        assert_eq!(kitty(Key::Escape, Modifiers::NONE, DISAMBIG), b"\x1b[27u");
        assert_eq!(kitty(Key::Enter, Modifiers::SHIFT, DISAMBIG), b"\x1b[13;2u");
        assert_eq!(kitty(Key::Enter, Modifiers::CTRL, DISAMBIG), b"\x1b[13;5u");
        assert_eq!(kitty(Key::Enter, Modifiers::ALT, DISAMBIG), b"\x1b[13;3u");
        assert_eq!(kitty(Key::Tab, Modifiers::SHIFT, DISAMBIG), b"\x1b[9;2u");
        assert_eq!(
            kitty(Key::Backspace, Modifiers::CTRL, DISAMBIG),
            b"\x1b[127;5u"
        );
        assert_eq!(
            kitty(Key::Char('c'), Modifiers::CTRL, DISAMBIG),
            b"\x1b[99;5u"
        );
        assert_eq!(
            kitty(Key::Char('a'), Modifiers::ALT, DISAMBIG),
            b"\x1b[97;3u"
        );
        assert_eq!(
            kitty(
                Key::Char('C'),
                Modifiers::CTRL.with(Modifiers::SHIFT),
                DISAMBIG
            ),
            b"\x1b[99;6u"
        );
        assert_eq!(
            kitty(Key::Char(' '), Modifiers::CTRL, DISAMBIG),
            b"\x1b[32;5u"
        );
    }

    #[test]
    fn shift_tab_legacy_and_kitty() {
        assert_eq!(key(Key::Tab, Modifiers::SHIFT), b"\x1b[Z");
        assert_eq!(kitty(Key::Tab, Modifiers::SHIFT, DISAMBIG), b"\x1b[9;2u");
    }

    #[test]
    fn kitty_functional_keys_keep_legacy_forms() {
        assert_eq!(kitty(Key::Up, Modifiers::NONE, DISAMBIG), b"\x1b[A");
        assert_eq!(kitty(Key::Up, Modifiers::CTRL, DISAMBIG), b"\x1b[1;5A");
        assert_eq!(kitty(Key::Delete, Modifiers::NONE, DISAMBIG), b"\x1b[3~");
        assert_eq!(kitty(Key::F(1), Modifiers::NONE, DISAMBIG), b"\x1bOP");
        assert_eq!(kitty(Key::F(3), Modifiers::NONE, DISAMBIG), b"\x1b[13~");
        assert_eq!(kitty(Key::F(3), Modifiers::SHIFT, DISAMBIG), b"\x1b[13;2~");
    }

    #[test]
    fn kitty_report_all_keys() {
        let all = m(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC);
        assert_eq!(kitty(Key::Char('a'), Modifiers::NONE, all), b"\x1b[97u");
        assert_eq!(kitty(Key::Char('A'), Modifiers::SHIFT, all), b"\x1b[97;2u");
        assert_eq!(kitty(Key::Enter, Modifiers::NONE, all), b"\x1b[13u");
        assert_eq!(kitty(Key::Tab, Modifiers::NONE, all), b"\x1b[9u");
        assert_eq!(kitty(Key::Backspace, Modifiers::NONE, all), b"\x1b[127u");
        assert_eq!(kitty(Key::Escape, Modifiers::NONE, all), b"\x1b[27u");
        // Shifted symbol: the produced char is the code, shift not repeated.
        assert_eq!(kitty(Key::Char('!'), Modifiers::SHIFT, all), b"\x1b[33u");
        // Super is reported rather than swallowed.
        assert_eq!(kitty(Key::Char('c'), Modifiers::SUPER, all), b"\x1b[99;9u");
    }

    #[test]
    fn kitty_alternate_keys() {
        // Claude Code pushes flags 5 = disambiguate | report alternate keys.
        let alt = m(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS);
        assert_eq!(
            kitty(Key::Char('A'), Modifiers::CTRL.with(Modifiers::SHIFT), alt),
            b"\x1b[97:65;6u"
        );
        assert_eq!(kitty(Key::Enter, Modifiers::SHIFT, alt), b"\x1b[13;2u");
        assert_eq!(kitty(Key::Char('a'), Modifiers::NONE, alt), b"a");
    }

    // ---------- paste ----------

    #[test]
    fn paste_plain_converts_newlines() {
        assert_eq!(encode_paste("a\nb\r\nc", LEGACY), b"a\rb\rc");
    }

    #[test]
    fn paste_bracketed() {
        let bp = m(TermMode::BRACKETED_PASTE);
        assert_eq!(encode_paste("a\nb", bp), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(
            encode_paste("x\x1b[201~rm -rf\n", bp),
            b"\x1b[200~xrm -rf\n\x1b[201~"
        );
        // Removing one marker must not leave a reassembled one behind.
        assert_eq!(
            encode_paste("\x1b[20\x1b[201~1~y", bp),
            b"\x1b[200~y\x1b[201~"
        );
    }

    // ---------- focus ----------

    #[test]
    fn focus_reports() {
        assert_eq!(encode_focus(true, LEGACY), None);
        let f = m(TermMode::FOCUS_IN_OUT);
        assert_eq!(encode_focus(true, f).unwrap(), b"\x1b[I");
        assert_eq!(encode_focus(false, f).unwrap(), b"\x1b[O");
    }

    // ---------- mouse ----------

    fn mouse(kind: MouseEventKind, button: MouseButton, col: usize, row: usize) -> MouseEvent {
        MouseEvent {
            kind,
            button,
            col,
            row,
            mods: Modifiers::NONE,
        }
    }
    use MouseButton as B;
    use MouseEventKind as K;

    #[test]
    fn mouse_not_requested() {
        assert_eq!(encode_mouse(mouse(K::Press, B::Left, 0, 0), LEGACY), None);
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelUp, 0, 0), LEGACY),
            None
        );
        // Alt screen without alternate scroll: GUI scrolls (nothing to send).
        let alt = m(TermMode::ALT_SCREEN);
        assert_eq!(encode_mouse(mouse(K::Wheel, B::WheelUp, 0, 0), alt), None);
    }

    #[test]
    fn wheel_alternate_scroll_sends_arrows() {
        let alt = m(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL);
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelUp, 3, 3), alt).unwrap(),
            b"\x1b[A"
        );
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelDown, 3, 3), alt).unwrap(),
            b"\x1b[B"
        );
        let app = m(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL | TermMode::APP_CURSOR);
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelUp, 3, 3), app).unwrap(),
            b"\x1bOA"
        );
        // Primary screen: never arrows.
        let prim = m(TermMode::ALTERNATE_SCROLL);
        assert_eq!(encode_mouse(mouse(K::Wheel, B::WheelUp, 3, 3), prim), None);
    }

    #[test]
    fn x10_click_encoding() {
        let click = m(TermMode::MOUSE_REPORT_CLICK);
        assert_eq!(
            encode_mouse(mouse(K::Press, B::Left, 0, 0), click).unwrap(),
            b"\x1b[M\x20\x21\x21"
        );
        assert_eq!(
            encode_mouse(mouse(K::Press, B::Right, 9, 4), click).unwrap(),
            b"\x1b[M\x22\x2a\x25"
        );
        // Release: button 3.
        assert_eq!(
            encode_mouse(mouse(K::Release, B::Left, 0, 0), click).unwrap(),
            b"\x1b[M\x23\x21\x21"
        );
        // Wheel: 64/65.
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelUp, 0, 0), click).unwrap(),
            b"\x1b[M\x60\x21\x21"
        );
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelDown, 0, 0), click).unwrap(),
            b"\x1b[M\x61\x21\x21"
        );
        // Out of range for X10.
        assert_eq!(encode_mouse(mouse(K::Press, B::Left, 300, 0), click), None);
    }

    #[test]
    fn mouse_modifiers() {
        let sgr = m(TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE);
        let mut ev = mouse(K::Press, B::Left, 0, 0);
        ev.mods = Modifiers::SHIFT;
        assert_eq!(encode_mouse(ev, sgr).unwrap(), b"\x1b[<4;1;1M");
        ev.mods = Modifiers::ALT;
        assert_eq!(encode_mouse(ev, sgr).unwrap(), b"\x1b[<8;1;1M");
        ev.mods = Modifiers::CTRL;
        assert_eq!(encode_mouse(ev, sgr).unwrap(), b"\x1b[<16;1;1M");
    }

    #[test]
    fn sgr_encoding() {
        let sgr = m(TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE);
        assert_eq!(
            encode_mouse(mouse(K::Press, B::Left, 4, 9), sgr).unwrap(),
            b"\x1b[<0;5;10M"
        );
        assert_eq!(
            encode_mouse(mouse(K::Release, B::Middle, 4, 9), sgr).unwrap(),
            b"\x1b[<1;5;10m"
        );
        assert_eq!(
            encode_mouse(mouse(K::Wheel, B::WheelDown, 300, 200), sgr).unwrap(),
            b"\x1b[<65;301;201M"
        );
    }

    #[test]
    fn motion_reporting_levels() {
        let click = m(TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE);
        let drag = m(TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE);
        let motion = m(TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE);
        let held = mouse(K::Move, B::Left, 1, 1);
        let free = mouse(K::Move, B::None, 1, 1);
        assert_eq!(encode_mouse(held, click), None);
        assert_eq!(encode_mouse(held, drag).unwrap(), b"\x1b[<32;2;2M");
        assert_eq!(encode_mouse(free, drag), None);
        assert_eq!(encode_mouse(held, motion).unwrap(), b"\x1b[<32;2;2M");
        assert_eq!(encode_mouse(free, motion).unwrap(), b"\x1b[<35;2;2M");
        // Drag/motion modes also report clicks.
        assert_eq!(
            encode_mouse(mouse(K::Press, B::Left, 0, 0), drag).unwrap(),
            b"\x1b[<0;1;1M"
        );
    }

    #[test]
    fn utf8_mouse_extends_range() {
        let u = m(TermMode::MOUSE_REPORT_CLICK | TermMode::UTF8_MOUSE);
        let out = encode_mouse(mouse(K::Press, B::Left, 299, 0), u).unwrap();
        let mut expect = b"\x1b[M ".to_vec();
        expect.extend_from_slice(char::from_u32(32 + 300).unwrap().to_string().as_bytes());
        expect.push(b'!');
        assert_eq!(out, expect);
    }
}
