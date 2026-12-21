//! Box-drawing lines and block elements drawn as rectangles instead of
//! font glyphs. Font glyphs for these rarely fill the cell exactly (our
//! cell height is rounded up, the width is fractional), which leaves seams
//! in TUI frames and in pixel-art such as Claude Code's logo. Pure: returns
//! rectangles relative to the cell's top-left.

/// A filled rectangle in pixels relative to the cell, with an opacity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub alpha: f32,
}

/// Up to four rectangles (enough for every glyph handled here).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rects {
    items: [Option<Rect>; 4],
}

impl Rects {
    fn push(&mut self, r: Rect) {
        if let Some(slot) = self.items.iter_mut().find(|s| s.is_none()) {
            *slot = Some(r);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Rect> + '_ {
        self.items.iter().flatten().copied()
    }
}

/// True when [`rects`] draws `ch`.
pub fn is_custom(ch: char) -> bool {
    lines(ch).is_some() || ('\u{2580}'..='\u{259f}').contains(&ch)
}

/// Line weights of a box-drawing char: (left, right, up, down), each
/// 0 = none, 1 = light, 2 = heavy. Rounded corners are drawn square.
fn lines(ch: char) -> Option<[u8; 4]> {
    Some(match ch {
        '─' => [1, 1, 0, 0],
        '━' => [2, 2, 0, 0],
        '│' => [0, 0, 1, 1],
        '┃' => [0, 0, 2, 2],
        '┌' | '╭' => [0, 1, 0, 1],
        '┏' => [0, 2, 0, 2],
        '┐' | '╮' => [1, 0, 0, 1],
        '┓' => [2, 0, 0, 2],
        '└' | '╰' => [0, 1, 1, 0],
        '┗' => [0, 2, 2, 0],
        '┘' | '╯' => [1, 0, 1, 0],
        '┛' => [2, 0, 2, 0],
        '├' => [0, 1, 1, 1],
        '┣' => [0, 2, 2, 2],
        '┤' => [1, 0, 1, 1],
        '┫' => [2, 0, 2, 2],
        '┬' => [1, 1, 0, 1],
        '┳' => [2, 2, 0, 2],
        '┴' => [1, 1, 1, 0],
        '┻' => [2, 2, 2, 0],
        '┼' => [1, 1, 1, 1],
        '╋' => [2, 2, 2, 2],
        '╴' => [1, 0, 0, 0],
        '╵' => [0, 0, 1, 0],
        '╶' => [0, 1, 0, 0],
        '╷' => [0, 0, 0, 1],
        '╸' => [2, 0, 0, 0],
        '╹' => [0, 0, 2, 0],
        '╺' => [0, 2, 0, 0],
        '╻' => [0, 0, 0, 2],
        _ => return None,
    })
}

/// Rectangles for `ch` in a `cw` × `ch_` cell, or `None` to use the font.
pub fn rects(ch: char, cw: f32, cell_h: f32) -> Option<Rects> {
    let mut out = Rects::default();
    if let Some([l, r, u, d]) = lines(ch) {
        let light = (cw / 8.0).round().max(1.0);
        let thick = |w: u8| if w >= 2 { light * 2.0 } else { light };
        // Centered on whole pixels so adjacent cells line up.
        let cx = (cw / 2.0).floor();
        let cy = (cell_h / 2.0).floor();
        // Horizontal: left half and right half (meeting past the center so
        // corners close).
        let hw = thick(l.max(r));
        let vw = thick(u.max(d));
        let hy = cy - (hw / 2.0).floor();
        let vx = cx - (vw / 2.0).floor();
        if l > 0 {
            out.push(rect(0.0, hy, vx + vw, thick(l)));
        }
        if r > 0 {
            out.push(rect(vx, hy, cw - vx, thick(r)));
        }
        if u > 0 {
            out.push(rect(vx, 0.0, thick(u), hy + hw));
        }
        if d > 0 {
            out.push(rect(vx, hy, thick(d), cell_h - hy));
        }
        return Some(out);
    }
    let (w, h) = (cw, cell_h);
    let frac = |n: u32| n as f32 / 8.0;
    match ch {
        '\u{2580}' => out.push(rect(0.0, 0.0, w, h / 2.0)),
        // Lower n/8 blocks.
        '\u{2581}'..='\u{2588}' => {
            let n = ch as u32 - 0x2580;
            let top = h * (1.0 - frac(n));
            out.push(rect(0.0, top, w, h - top));
        }
        // Left n/8 blocks (U+2589 is 7/8 ... U+258F is 1/8).
        '\u{2589}'..='\u{258f}' => {
            let n = 8 - (ch as u32 - 0x2588);
            out.push(rect(0.0, 0.0, w * frac(n), h));
        }
        '\u{2590}' => out.push(rect(w / 2.0, 0.0, w / 2.0, h)),
        '\u{2591}' => out.push(shade(w, h, 0.25)),
        '\u{2592}' => out.push(shade(w, h, 0.5)),
        '\u{2593}' => out.push(shade(w, h, 0.75)),
        '\u{2594}' => out.push(rect(0.0, 0.0, w, h / 8.0)),
        '\u{2595}' => out.push(rect(w * 7.0 / 8.0, 0.0, w / 8.0, h)),
        '\u{2596}'..='\u{259f}' => {
            // Quadrants: bits UL, UR, LL, LR.
            let bits: u8 = match ch {
                '\u{2596}' => 0b0010,
                '\u{2597}' => 0b0001,
                '\u{2598}' => 0b1000,
                '\u{2599}' => 0b1011,
                '\u{259a}' => 0b1001,
                '\u{259b}' => 0b1110,
                '\u{259c}' => 0b1101,
                '\u{259d}' => 0b0100,
                '\u{259e}' => 0b0110,
                _ => 0b0111, // U+259F
            };
            let (hw, hh) = (w / 2.0, h / 2.0);
            for (bit, x, y) in [
                (0b1000, 0.0, 0.0),
                (0b0100, hw, 0.0),
                (0b0010, 0.0, hh),
                (0b0001, hw, hh),
            ] {
                if bits & bit != 0 {
                    out.push(rect(x, y, hw, hh));
                }
            }
        }
        _ => return None,
    }
    Some(out)
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect {
        x,
        y,
        w,
        h,
        alpha: 1.0,
    }
}

fn shade(w: f32, h: f32, alpha: f32) -> Rect {
    Rect {
        alpha,
        ..rect(0.0, 0.0, w, h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(ch: char) -> Vec<Rect> {
        rects(ch, 8.0, 17.0).unwrap().iter().collect()
    }

    /// Area covered (rects may overlap at line joins; fine for blocks).
    fn area(ch: char) -> f32 {
        all(ch).iter().map(|r| r.w * r.h).sum()
    }

    #[test]
    fn horizontal_line_spans_the_cell() {
        let r = all('─');
        let left = r.iter().map(|r| r.x).fold(f32::MAX, f32::min);
        let right = r.iter().map(|r| r.x + r.w).fold(0.0, f32::max);
        assert_eq!((left, right), (0.0, 8.0));
        assert!(r.iter().all(|r| r.h == 1.0 && r.y == 8.0));
    }

    #[test]
    fn vertical_line_spans_the_row() {
        let r = all('│');
        let top = r.iter().map(|r| r.y).fold(f32::MAX, f32::min);
        let bottom = r.iter().map(|r| r.y + r.h).fold(0.0, f32::max);
        assert_eq!((top, bottom), (0.0, 17.0));
        assert!(r.iter().all(|r| r.w == 1.0 && r.x == 4.0));
    }

    #[test]
    fn corners_meet_and_heavy_is_thicker() {
        // ┌: right arm and down arm share the center pixel.
        let r = all('┌');
        assert_eq!(r.len(), 2);
        assert!(r.iter().any(|r| r.x == 4.0 && r.y == 8.0 && r.h == 9.0));
        assert!(all('━').iter().all(|r| r.h == 2.0));
        assert_eq!(all('╭'), all('┌'));
        assert_eq!(all('┼').len(), 4);
    }

    #[test]
    fn blocks() {
        assert_eq!(area('█'), 8.0 * 17.0);
        assert_eq!(area('▀'), 8.0 * 8.5);
        assert_eq!(area('▄'), 8.0 * 8.5);
        assert_eq!(area('▌'), 4.0 * 17.0);
        assert_eq!(area('▐'), 4.0 * 17.0);
        assert_eq!(area('▁'), 8.0 * 17.0 / 8.0);
        assert_eq!(area('▏'), 1.0 * 17.0);
        assert_eq!(all('▚').len(), 2);
        assert_eq!(all('▟').len(), 3);
        assert_eq!(all('▒')[0].alpha, 0.5);
    }

    #[test]
    fn others_use_the_font() {
        for c in ['a', ' ', '═', '┄', '⏺', '界'] {
            assert!(rects(c, 8.0, 17.0).is_none(), "{c}");
            assert!(!is_custom(c), "{c}");
        }
        assert!(is_custom('█') && is_custom('│'));
    }
}
