//! The sketch itself (pure): shapes in canvas pixels, undo / redo, the
//! eraser's hit test and the export (an SVG, rasterized to a PNG by resvg).

use std::sync::{Arc, OnceLock};

/// An RGB colour, `0xRRGGBB`.
pub type Rgb = u32;

/// The swatches, in toolbar order.
pub const COLORS: &[Rgb] = &[
    0x1f2328, // ink
    0x8b949e, // grey
    0xe5484d, // red
    0xf76b15, // orange
    0xf5c400, // yellow
    0x30a46c, // green
    0x0090ff, // blue
    0x8e4ec6, // purple
    0xffffff, // white (over a fill)
];

/// The stroke sizes: line width and the matching text size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Small,
    Medium,
    Large,
}

impl Size {
    pub const ALL: [Size; 3] = [Size::Small, Size::Medium, Size::Large];

    pub fn width(self) -> f32 {
        match self {
            Size::Small => 2.,
            Size::Medium => 4.,
            Size::Large => 8.,
        }
    }

    pub fn text(self) -> f32 {
        match self {
            Size::Small => 16.,
            Size::Medium => 24.,
            Size::Large => 36.,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

pub fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// Freehand.
    Pen(Vec<Pt>),
    Line(Pt, Pt),
    /// A line with a head at the second point.
    Arrow(Pt, Pt),
    /// Two opposite corners.
    Rect(Pt, Pt, bool),
    /// The bounding box's opposite corners; `true`: filled.
    Ellipse(Pt, Pt, bool),
    /// One line of text, its top-left corner at the point.
    Text(Pt, String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub kind: Kind,
    pub color: Rgb,
    pub size: Size,
}

impl Shape {
    pub fn width(&self) -> f32 {
        self.size.width()
    }

    /// The point is on the shape (within `slop` pixels of its stroke, or
    /// inside it when filled): what the eraser takes.
    pub fn hit(&self, p: Pt, slop: f32) -> bool {
        let tol = self.width() / 2. + slop;
        match &self.kind {
            Kind::Pen(pts) => match pts.as_slice() {
                [] => false,
                [a] => dist(*a, p) <= tol,
                _ => pts.windows(2).any(|w| seg_dist(p, w[0], w[1]) <= tol),
            },
            Kind::Line(a, b) => seg_dist(p, *a, *b) <= tol,
            Kind::Arrow(a, b) => {
                seg_dist(p, *a, *b) <= tol
                    || arrow_head(*a, *b, self.width())
                        .iter()
                        .any(|h| seg_dist(p, *b, *h) <= tol)
            }
            Kind::Rect(a, b, fill) => {
                let (l, t, r, btm) = norm(*a, *b);
                let inside = p.x >= l && p.x <= r && p.y >= t && p.y <= btm;
                if *fill && inside {
                    return true;
                }
                let corners = [pt(l, t), pt(r, t), pt(r, btm), pt(l, btm)];
                (0..4).any(|i| seg_dist(p, corners[i], corners[(i + 1) % 4]) <= tol)
            }
            Kind::Ellipse(a, b, fill) => {
                let (l, t, r, btm) = norm(*a, *b);
                let (cx, cy) = ((l + r) / 2., (t + btm) / 2.);
                let (rx, ry) = (((r - l) / 2.).max(0.5), ((btm - t) / 2.).max(0.5));
                let k = (((p.x - cx) / rx).powi(2) + ((p.y - cy) / ry).powi(2)).sqrt();
                (*fill && k <= 1.) || (k - 1.).abs() * rx.min(ry) <= tol
            }
            Kind::Text(at, text) => {
                let (w, h) = text_box(text, self.size.text());
                p.x >= at.x - slop
                    && p.x <= at.x + w + slop
                    && p.y >= at.y - slop
                    && p.y <= at.y + h + slop
            }
        }
    }
}

/// The rough box a line of text takes (the eraser's hit area).
pub fn text_box(text: &str, size: f32) -> (f32, f32) {
    (text.chars().count() as f32 * size * 0.55, size * 1.25)
}

/// Left, top, right, bottom of the box between two corners.
pub fn norm(a: Pt, b: Pt) -> (f32, f32, f32, f32) {
    (a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y))
}

fn dist(a: Pt, b: Pt) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

/// Distance from `p` to the segment `a`–`b`.
fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len2 = dx * dx + dy * dy;
    if len2 == 0. {
        return dist(p, a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0., 1.);
    dist(p, pt(a.x + t * dx, a.y + t * dy))
}

/// The two ends of an arrow head at `b` (each drawn as a line from `b`).
pub fn arrow_head(a: Pt, b: Pt, width: f32) -> [Pt; 2] {
    let len = (width * 3.5).max(12.);
    let ang = (b.y - a.y).atan2(b.x - a.x);
    let spread = 0.45_f32;
    [
        ang + std::f32::consts::PI - spread,
        ang + std::f32::consts::PI + spread,
    ]
    .map(|t| pt(b.x + len * t.cos(), b.y + len * t.sin()))
}

/// The ellipse in the box as a closed polygon (for drawing).
pub fn ellipse_points(a: Pt, b: Pt) -> Vec<Pt> {
    let (l, t, r, btm) = norm(a, b);
    let (cx, cy, rx, ry) = ((l + r) / 2., (t + btm) / 2., (r - l) / 2., (btm - t) / 2.);
    let n = 72;
    (0..n)
        .map(|i| {
            let th = i as f32 / n as f32 * std::f32::consts::TAU;
            pt(cx + rx * th.cos(), cy + ry * th.sin())
        })
        .collect()
}

/// One undoable change.
#[derive(Clone, Debug, PartialEq)]
enum Op {
    Add(Shape),
    /// The shape erased, and where it was.
    Remove(usize, Shape),
    /// Everything, before Clear.
    Clear(Vec<Shape>),
}

/// The shapes, bottom first, with their undo / redo history.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    shapes: Vec<Shape>,
    undo: Vec<Op>,
    redo: Vec<Op>,
}

impl Scene {
    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn apply(&mut self, op: Op) {
        match &op {
            Op::Add(s) => self.shapes.push(s.clone()),
            Op::Remove(i, _) => {
                self.shapes.remove(*i);
            }
            Op::Clear(_) => self.shapes.clear(),
        }
        self.undo.push(op);
    }

    fn record(&mut self, op: Op) {
        self.redo.clear();
        self.apply(op);
    }

    /// Add a shape (an empty text or a pen without points is dropped).
    pub fn add(&mut self, shape: Shape) {
        match &shape.kind {
            Kind::Text(_, t) if t.trim().is_empty() => return,
            Kind::Pen(p) if p.is_empty() => return,
            _ => {}
        }
        self.record(Op::Add(shape));
    }

    /// Erase the topmost shape at `p`. Returns true when one went.
    pub fn erase_at(&mut self, p: Pt, slop: f32) -> bool {
        let Some(i) = self.shapes.iter().rposition(|s| s.hit(p, slop)) else {
            return false;
        };
        let s = self.shapes[i].clone();
        self.record(Op::Remove(i, s));
        true
    }

    pub fn clear(&mut self) {
        if !self.shapes.is_empty() {
            let all = self.shapes.clone();
            self.record(Op::Clear(all));
        }
    }

    pub fn undo(&mut self) {
        let Some(op) = self.undo.pop() else { return };
        match &op {
            Op::Add(_) => {
                self.shapes.pop();
            }
            Op::Remove(i, s) => self.shapes.insert(*i, s.clone()),
            Op::Clear(all) => self.shapes = all.clone(),
        }
        self.redo.push(op);
    }

    pub fn redo(&mut self) {
        if let Some(op) = self.redo.pop() {
            self.apply(op);
        }
    }
}

// ---- export ----------------------------------------------------------------

/// The fonts text is drawn with, in order (usvg takes the first it has).
const FONT_FAMILIES: &str = "'Segoe UI', 'Helvetica Neue', Arial, 'DejaVu Sans', \
                             'Liberation Sans', sans-serif";

/// The long side of the PNG Claude gets (it scales larger ones down).
pub const EXPORT_LONG_SIDE: f32 = 1600.;

fn hex(c: Rgb) -> String {
    format!("#{c:06x}")
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn poly(points: &[Pt], close: bool) -> String {
    let mut d = String::new();
    for (i, p) in points.iter().enumerate() {
        d.push_str(if i == 0 { "M" } else { " L" });
        d.push_str(&format!("{:.1} {:.1}", p.x, p.y));
    }
    if close {
        d.push_str(" Z");
    }
    d
}

/// The scene as an SVG of `w`×`h` canvas pixels on white, drawn `scale`
/// times larger.
pub fn to_svg(scene: &Scene, w: f32, h: f32, scale: f32) -> String {
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{:.0}\" height=\"{:.0}\" \
         viewBox=\"0 0 {w:.1} {h:.1}\" preserveAspectRatio=\"none\">\n<rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/>\n",
        (w * scale).round(),
        (h * scale).round(),
    );
    for s in scene.shapes() {
        let c = hex(s.color);
        let sw = s.width();
        let stroke = format!(
            "fill=\"none\" stroke=\"{c}\" stroke-width=\"{sw}\" stroke-linecap=\"round\" \
             stroke-linejoin=\"round\""
        );
        let paint = |fill: bool| {
            if fill {
                format!(
                    "fill=\"{c}\" stroke=\"{c}\" stroke-width=\"{sw}\" stroke-linejoin=\"round\""
                )
            } else {
                stroke.clone()
            }
        };
        let el = match &s.kind {
            Kind::Pen(pts) if pts.len() == 1 => format!(
                "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{}\" fill=\"{c}\"/>",
                pts[0].x,
                pts[0].y,
                sw / 2.
            ),
            Kind::Pen(pts) => format!("<path d=\"{}\" {stroke}/>", poly(pts, false)),
            Kind::Line(a, b) => format!("<path d=\"{}\" {stroke}/>", poly(&[*a, *b], false)),
            Kind::Arrow(a, b) => {
                let [h1, h2] = arrow_head(*a, *b, sw);
                format!(
                    "<path d=\"{} {}\" {stroke}/>",
                    poly(&[*a, *b], false),
                    poly(&[h1, *b, h2], false)
                )
            }
            Kind::Rect(a, b, fill) => {
                let (l, t, r, btm) = norm(*a, *b);
                format!(
                    "<rect x=\"{l:.1}\" y=\"{t:.1}\" width=\"{:.1}\" height=\"{:.1}\" {}/>",
                    r - l,
                    btm - t,
                    paint(*fill)
                )
            }
            Kind::Ellipse(a, b, fill) => {
                let (l, t, r, btm) = norm(*a, *b);
                format!(
                    "<ellipse cx=\"{:.1}\" cy=\"{:.1}\" rx=\"{:.1}\" ry=\"{:.1}\" {}/>",
                    (l + r) / 2.,
                    (t + btm) / 2.,
                    (r - l) / 2.,
                    (btm - t) / 2.,
                    paint(*fill)
                )
            }
            Kind::Text(at, text) => {
                let size = s.size.text();
                // The canvas draws the line's box from its top; the
                // baseline sits about one font size below it.
                format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"{FONT_FAMILIES}\" \
                     font-size=\"{size}\" fill=\"{c}\" xml:space=\"preserve\">{}</text>",
                    at.x,
                    at.y + size * 1.0,
                    esc(text)
                )
            }
        };
        out.push_str(&el);
        out.push('\n');
    }
    out.push_str("</svg>\n");
    out
}

/// The export scale for a `w`×`h` canvas: its long side becomes
/// [`EXPORT_LONG_SIDE`], at most twice the size and never smaller.
pub fn export_scale(w: f32, h: f32) -> f32 {
    (EXPORT_LONG_SIDE / w.max(h).max(1.)).clamp(1., 2.)
}

/// The system fonts, loaded once (the first export takes a moment).
fn fonts() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
}

/// The scene as a PNG (run it off the UI thread).
pub fn render_png(scene: &Scene, w: f32, h: f32) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context as _;
    let svg = to_svg(scene, w, h, export_scale(w, h));
    let opts = usvg::Options {
        fontdb: fonts(),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(&svg, &opts).context("sketch SVG")?;
    let size = tree.size().to_int_size();
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(size.width(), size.height()).context("sketch too large")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::default(),
        &mut pixmap.as_mut(),
    );
    // Opaque (a white background), so premultiplied is straight.
    let img = image::RgbaImage::from_raw(pixmap.width(), pixmap.height(), pixmap.take())
        .context("sketch raster")?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .context("encode sketch")?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(kind: Kind) -> Shape {
        Shape {
            kind,
            color: 0xe5484d,
            size: Size::Medium,
        }
    }

    #[test]
    fn undo_redo_add_erase_clear() {
        let mut s = Scene::default();
        s.add(shape(Kind::Line(pt(0., 0.), pt(100., 0.))));
        s.add(shape(Kind::Rect(pt(10., 10.), pt(50., 50.), true)));
        assert_eq!(s.shapes().len(), 2);
        // The filled rect is on top: the eraser takes it, not the line.
        assert!(s.erase_at(pt(30., 30.), 4.));
        assert_eq!(s.shapes().len(), 1);
        assert!(!s.erase_at(pt(300., 300.), 4.));
        s.undo();
        assert!(matches!(s.shapes()[1].kind, Kind::Rect(..)));
        s.clear();
        assert!(s.is_empty());
        s.undo();
        assert_eq!(s.shapes().len(), 2);
        s.undo();
        s.undo();
        assert!(s.is_empty() && !s.can_undo());
        s.redo();
        s.redo();
        assert_eq!(s.shapes().len(), 2);
        // A new change drops what could be redone.
        s.undo();
        s.add(shape(Kind::Pen(vec![pt(1., 1.)])));
        assert!(!s.can_redo());
    }

    #[test]
    fn empty_text_and_pen_are_dropped() {
        let mut s = Scene::default();
        s.add(shape(Kind::Text(pt(0., 0.), "  ".into())));
        s.add(shape(Kind::Pen(vec![])));
        assert!(s.is_empty() && !s.can_undo());
    }

    #[test]
    fn hits() {
        let ring = shape(Kind::Ellipse(pt(0., 0.), pt(100., 60.), false));
        assert!(ring.hit(pt(100., 30.), 3.));
        assert!(!ring.hit(pt(50., 30.), 3.));
        let disc = shape(Kind::Ellipse(pt(0., 0.), pt(100., 60.), true));
        assert!(disc.hit(pt(50., 30.), 3.));
        let frame = shape(Kind::Rect(pt(0., 0.), pt(100., 100.), false));
        assert!(frame.hit(pt(0., 50.), 3.) && !frame.hit(pt(50., 50.), 3.));
        let pen = shape(Kind::Pen(vec![pt(0., 0.), pt(10., 10.), pt(20., 0.)]));
        assert!(pen.hit(pt(15., 5.), 2.) && !pen.hit(pt(10., 0.), 2.));
        let arrow = shape(Kind::Arrow(pt(0., 0.), pt(100., 0.)));
        let [h, _] = arrow_head(pt(0., 0.), pt(100., 0.), 4.);
        assert!(arrow.hit(h, 1.));
        let text = shape(Kind::Text(pt(10., 10.), "Hello".into()));
        assert!(text.hit(pt(20., 20.), 0.) && !text.hit(pt(200., 20.), 0.));
    }

    #[test]
    fn svg_escapes_text() {
        let mut s = Scene::default();
        s.add(shape(Kind::Text(pt(5., 5.), "a<b & \"c\"".into())));
        let svg = to_svg(&s, 200., 100., 2.);
        assert!(svg.contains("a&lt;b &amp; &quot;c&quot;"));
        assert!(svg.contains("width=\"400\" height=\"200\""));
    }

    #[test]
    fn export_scale_bounds() {
        assert_eq!(export_scale(400., 300.), 2.);
        assert_eq!(export_scale(1000., 600.), 1.6);
        assert_eq!(export_scale(2400., 1000.), 1.);
    }

    #[test]
    fn renders_a_png() {
        let mut s = Scene::default();
        s.add(shape(Kind::Rect(pt(10., 10.), pt(60., 40.), true)));
        s.add(shape(Kind::Arrow(pt(70., 20.), pt(150., 60.))));
        s.add(shape(Kind::Text(pt(10., 60.), "Boss room".into())));
        let png = render_png(&s, 200., 100.).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!((img.width(), img.height()), (400, 200));
        // White background, red inside the filled rect.
        assert_eq!(img.get_pixel(390, 190).0, [255, 255, 255, 255]);
        // An odd size scales by a fraction: no see-through edge.
        let png = render_png(&s, 963., 557.).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.get_pixel(0, 200).0, [255, 255, 255, 255]);
        assert_eq!(img.get_pixel(60, 50).0, [0xe5, 0x48, 0x4d, 255]);
    }
}
