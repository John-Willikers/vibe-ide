//! The push-to-talk hotkey: `Ctrl+Alt+J`-style specs, parsed into
//! modifiers and a Windows virtual-key code (the tray registers it with
//! `RegisterHotKey`, which also fires over a fullscreen game). Pressing
//! it makes Jarvis listen without the wake word, even while muted.

/// A parsed hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// The Windows virtual-key code.
    pub vk: u32,
}

impl Hotkey {
    /// `RegisterHotKey`'s modifier flags (`MOD_ALT` 1, `MOD_CONTROL` 2,
    /// `MOD_SHIFT` 4, `MOD_WIN` 8), with `MOD_NOREPEAT` (0x4000): holding
    /// the key fires once.
    pub fn modifiers(self) -> u32 {
        let mut m = 0x4000;
        if self.alt {
            m |= 1;
        }
        if self.ctrl {
            m |= 2;
        }
        if self.shift {
            m |= 4;
        }
        if self.win {
            m |= 8;
        }
        m
    }
}

/// Parse `Ctrl+Alt+J`, `ctrl + shift + f9`, `Pause`... Keys without a
/// modifier are only allowed for F13-F24, Pause and Scroll Lock (a bare
/// letter would be stolen from every app).
pub fn parse(spec: &str) -> Result<Hotkey, String> {
    let parts: Vec<String> = spec.split('+').map(|p| p.trim().to_lowercase()).collect();
    if parts.iter().any(String::is_empty) {
        return Err(format!("\"{spec}\" isn't a hotkey (like Ctrl+Alt+J)"));
    }
    let (key, mods) = parts.split_last().ok_or("no key")?;
    let mut h = Hotkey {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        vk: 0,
    };
    for m in mods {
        match m.as_str() {
            "ctrl" | "control" => h.ctrl = true,
            "alt" => h.alt = true,
            "shift" => h.shift = true,
            "win" | "windows" | "super" | "meta" => h.win = true,
            other => {
                return Err(format!(
                    "\"{other}\" isn't a modifier (Ctrl, Alt, Shift, Win)"
                ));
            }
        }
    }
    h.vk = vk(key).ok_or_else(|| format!("\"{key}\" isn't a key I know"))?;
    let lonely_ok = matches!(h.vk, 0x7C..=0x87 | 0x13 | 0x91);
    if !(h.ctrl || h.alt || h.win) && !lonely_ok {
        return Err(format!(
            "\"{spec}\" needs Ctrl, Alt or Win (or use F13-F24, Pause, Scroll Lock)"
        ));
    }
    Ok(h)
}

/// The virtual-key code of a key name.
fn vk(key: &str) -> Option<u32> {
    let k = key.trim();
    if k.len() == 1 {
        let c = k.chars().next()?.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            return Some(c as u32);
        }
        return match c {
            '`' => Some(0xC0),
            '-' => Some(0xBD),
            '=' => Some(0xBB),
            '[' => Some(0xDB),
            ']' => Some(0xDD),
            ';' => Some(0xBA),
            '\'' => Some(0xDE),
            ',' => Some(0xBC),
            '.' => Some(0xBE),
            '/' => Some(0xBF),
            '\\' => Some(0xDC),
            _ => None,
        };
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x70 + n - 1);
    }
    Some(match k {
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "pause" | "break" => 0x13,
        "scrolllock" | "scroll lock" | "scroll" => 0x91,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "backquote" | "grave" | "tilde" => 0xC0,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys_parse() {
        let h = parse("Ctrl+Alt+J").unwrap();
        assert!(h.ctrl && h.alt && !h.shift && !h.win);
        assert_eq!(h.vk, b'J' as u32);
        assert_eq!(h.modifiers(), 0x4000 | 1 | 2);
        let h = parse(" ctrl + shift + f9 ").unwrap();
        assert!(h.ctrl && h.shift);
        assert_eq!(h.vk, 0x78);
        assert_eq!(parse("Win+Space").unwrap().vk, 0x20);
        assert_eq!(parse("Alt+`").unwrap().vk, 0xC0);
        assert_eq!(parse("F13").unwrap().vk, 0x7C);
        assert_eq!(parse("Pause").unwrap().vk, 0x13);
        // The panic stop's default.
        assert_eq!(parse("Ctrl+Alt+Esc").unwrap().vk, 0x1B);
        assert!(parse("J").is_err());
        assert!(parse("Shift+J").is_err());
        assert!(parse("Ctrl+").is_err());
        assert!(parse("Hyper+J").is_err());
        assert!(parse("Ctrl+Banana").is_err());
        assert!(parse("").is_err());
    }
}
