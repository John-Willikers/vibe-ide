//! Color palette and resolution of terminal colors to RGB.

use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

/// Factor applied to a color for the DIM (faint) attribute, as alacritty does.
const DIM_FACTOR: f32 = 0.66;

/// Default colors of the terminal. Program-set colors (OSC 4/10/11/12)
/// override these per terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    /// The 16 ANSI colors (normal 0-7, bright 8-15).
    pub ansi: [Rgb; 16],
}

const fn hex(h: u32) -> Rgb {
    Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    }
}

impl Default for Palette {
    /// Dark theme: fg #d4d4d4 on bg #1e1e1e with the standard xterm colors.
    fn default() -> Self {
        Palette {
            foreground: hex(0xd4d4d4),
            background: hex(0x1e1e1e),
            cursor: hex(0xd4d4d4),
            ansi: [
                hex(0x000000),
                hex(0xcd0000),
                hex(0x00cd00),
                hex(0xcdcd00),
                hex(0x0000ee),
                hex(0xcd00cd),
                hex(0x00cdcd),
                hex(0xe5e5e5),
                hex(0x7f7f7f),
                hex(0xff0000),
                hex(0x00ff00),
                hex(0xffff00),
                hex(0x5c5cff),
                hex(0xff00ff),
                hex(0x00ffff),
                hex(0xffffff),
            ],
        }
    }
}

/// Scale a color toward black for the DIM attribute.
pub fn dim(c: Rgb) -> Rgb {
    let f = |v: u8| (v as f32 * DIM_FACTOR) as u8;
    Rgb {
        r: f(c.r),
        g: f(c.g),
        b: f(c.b),
    }
}

impl Palette {
    /// Default RGB of xterm 256-color index `i` (no program overrides).
    pub fn indexed(&self, i: u8) -> Rgb {
        match i {
            0..=15 => self.ansi[i as usize],
            16..=231 => {
                let i = i - 16;
                let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
                Rgb {
                    r: v(i / 36),
                    g: v((i / 6) % 6),
                    b: v(i % 6),
                }
            }
            _ => {
                let g = 8 + (i - 232) * 10;
                Rgb { r: g, g, b: g }
            }
        }
    }

    /// Default RGB of a named color (no program overrides).
    pub fn named(&self, n: NamedColor) -> Rgb {
        let i = n as usize;
        match n {
            _ if i < 16 => self.ansi[i],
            NamedColor::Foreground | NamedColor::BrightForeground => self.foreground,
            NamedColor::Background => self.background,
            NamedColor::Cursor => self.cursor,
            NamedColor::DimForeground => dim(self.foreground),
            _ => {
                // DimBlack..=DimWhite
                let base = i - NamedColor::DimBlack as usize;
                dim(self.ansi[base.min(7)])
            }
        }
    }

    /// Resolve a cell color, honouring program-set overrides in `colors`.
    pub fn resolve(&self, color: Color, colors: &Colors) -> Rgb {
        match color {
            Color::Spec(rgb) => rgb,
            Color::Indexed(i) => colors[i as usize].unwrap_or_else(|| self.indexed(i)),
            Color::Named(n) => colors[n].unwrap_or_else(|| self.named(n)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_dark_theme() {
        let p = Palette::default();
        assert_eq!(p.foreground, hex(0xd4d4d4));
        assert_eq!(p.background, hex(0x1e1e1e));
        assert_eq!(p.indexed(1), hex(0xcd0000));
        assert_eq!(p.indexed(12), hex(0x5c5cff));
    }

    #[test]
    fn cube_and_grayscale() {
        let p = Palette::default();
        assert_eq!(p.indexed(16), hex(0x000000));
        assert_eq!(p.indexed(196), hex(0xff0000));
        assert_eq!(p.indexed(208), hex(0xff8700));
        assert_eq!(p.indexed(231), hex(0xffffff));
        assert_eq!(p.indexed(232), hex(0x080808));
        assert_eq!(p.indexed(255), hex(0xeeeeee));
    }

    #[test]
    fn overrides_win() {
        let p = Palette::default();
        let mut c = Colors::default();
        c[3] = Some(hex(0x123456));
        c[NamedColor::Background] = Some(hex(0x000001));
        assert_eq!(p.resolve(Color::Indexed(3), &c), hex(0x123456));
        assert_eq!(
            p.resolve(Color::Named(NamedColor::Yellow), &c),
            hex(0x123456)
        );
        assert_eq!(
            p.resolve(Color::Named(NamedColor::Background), &c),
            hex(0x000001)
        );
        assert_eq!(p.resolve(Color::Spec(hex(0xabcdef)), &c), hex(0xabcdef));
    }

    #[test]
    fn dim_named() {
        let p = Palette::default();
        assert_eq!(p.named(NamedColor::DimRed), dim(hex(0xcd0000)));
        assert_eq!(p.named(NamedColor::DimForeground), dim(p.foreground));
    }
}
