//! Inline previews of what a tool call read or returned
//! ([`vibe_proto::ToolMedia`]): images and SVG drawings as pictures, PDFs
//! as their first pages, HTML files as a card that opens them as a page.
//! Clicking a picture opens it full size in the page view.
//!
//! Preparing (probing an image, rasterizing PDF pages) is blocking work:
//! [`prepare`] runs on the background executor, once per media.

use std::io::Cursor;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use vibe_proto::ToolMedia;

use crate::diff_view::image::{ImageKind, probe};

/// Tallest preview, in px.
pub const MAX_H: f32 = 260.;
/// Widest picture preview, in px.
pub const MAX_W: f32 = 480.;
/// PDF pages rasterized (the first ones).
pub const MAX_PDF_PAGES: usize = 6;
/// Width PDF pages are rasterized at, in px (crisp when opened).
const PDF_PAGE_W: f32 = 1200.;

/// How the chat shows one [`ToolMedia`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A raster image or an SVG drawing.
    Picture,
    Pdf,
    Html,
}

/// `None` for media the chat can't show.
pub fn kind(media_type: &str) -> Option<Kind> {
    match media_type {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/svg+xml" => {
            Some(Kind::Picture)
        }
        "application/pdf" => Some(Kind::Pdf),
        "text/html" => Some(Kind::Html),
        _ => None,
    }
}

/// One picture ready to draw: its bytes in a format gpui decodes, and its
/// size in px.
#[derive(Debug, Clone)]
pub struct Picture {
    pub format: gpui::ImageFormat,
    pub bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
}

impl Picture {
    /// Preview size: at most [`MAX_W`] × `max_h`, never scaled up.
    pub fn fit(&self, max_h: f32) -> (f32, f32) {
        fit(self.width, self.height, MAX_W, max_h)
    }
}

/// A PDF page's thumbnail size: small enough for a row of them.
pub fn page_fit(p: &Picture) -> (f32, f32) {
    fit(p.width, p.height, 240., 180.)
}

/// `w` × `h` scaled down (never up) to fit `max_w` × `max_h`.
pub fn fit(w: u32, h: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let s = (max_w / w).min(max_h / h).min(1.);
    ((w * s).max(1.), (h * s).max(1.))
}

/// A prepared [`ToolMedia`].
#[derive(Debug, Clone)]
pub enum Prepared {
    Picture(Picture),
    /// The first pages (at most [`MAX_PDF_PAGES`]) and the page count.
    Pdf {
        pages: Vec<Picture>,
        total: usize,
    },
    /// An HTML document (as text) and its size in bytes.
    Html {
        html: Arc<str>,
        size: usize,
    },
}

/// Make `m` ready to draw. Blocking: run it off the UI thread.
pub fn prepare(m: &ToolMedia) -> Result<Prepared> {
    match kind(&m.media_type) {
        Some(Kind::Picture) => {
            picture(&m.data, m.media_type == "image/svg+xml").map(Prepared::Picture)
        }
        Some(Kind::Pdf) => {
            let (pages, total) = pdf_pages(&m.data, MAX_PDF_PAGES)?;
            Ok(Prepared::Pdf { pages, total })
        }
        Some(Kind::Html) => Ok(Prepared::Html {
            html: String::from_utf8_lossy(&m.data).into(),
            size: m.data.len(),
        }),
        None => bail!("can't show {}", m.media_type),
    }
}

fn picture(bytes: &[u8], svg: bool) -> Result<Picture> {
    let kind = if svg {
        ImageKind::Svg
    } else {
        ImageKind::Raster
    };
    let p = probe(bytes, kind)?;
    Ok(Picture {
        format: p.format,
        bytes: bytes.into(),
        width: p.width,
        height: p.height,
    })
}

/// The first `max` pages of a PDF as PNG pictures, and its page count.
pub fn pdf_pages(bytes: &[u8], max: usize) -> Result<(Vec<Picture>, usize)> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_syntax::Pdf;
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

    let data = bytes.to_vec();
    // A malformed PDF must not take the app down.
    std::panic::catch_unwind(move || {
        let pdf = Pdf::new(data).map_err(|e| anyhow::anyhow!("not a readable PDF: {e:?}"))?;
        let pages = pdf.pages();
        let total = pages.len();
        if total == 0 {
            bail!("the PDF has no pages");
        }
        let cache = RenderCache::new();
        let settings = InterpreterSettings::default();
        let mut out = Vec::new();
        for page in pages.iter().take(max) {
            let (w, h) = page.render_dimensions();
            // Fit PDF_PAGE_W wide, and keep absurd page sizes bounded.
            let scale = (PDF_PAGE_W / w.max(1.)).min(4000. / h.max(1.));
            let pixmap = render(
                page,
                &cache,
                &settings,
                &RenderSettings::default(),
                &PixmapSettings {
                    x_scale: scale,
                    y_scale: scale,
                    bg_color: WHITE,
                },
            );
            let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
            let png = pixmap.into_png().context("encoding a PDF page")?;
            out.push(Picture {
                format: gpui::ImageFormat::Png,
                bytes: png.into(),
                width,
                height,
            });
        }
        Ok((out, total))
    })
    .unwrap_or_else(|_| bail!("the PDF couldn't be drawn"))
}

/// A whole page showing `pictures` full width, one under another, on the
/// theme's background, titled `title`.
pub fn gallery_page(title: &str, pictures: &[Picture], bg: &str) -> String {
    let mut body = String::new();
    for p in pictures {
        let mime = match p.format {
            gpui::ImageFormat::Png => "image/png",
            gpui::ImageFormat::Jpeg => "image/jpeg",
            gpui::ImageFormat::Gif => "image/gif",
            gpui::ImageFormat::Webp => "image/webp",
            gpui::ImageFormat::Bmp => "image/bmp",
            gpui::ImageFormat::Svg => "image/svg+xml",
            _ => "application/octet-stream",
        };
        body.push_str(&format!(
            "<img src=\"data:{mime};base64,{}\" width=\"{}\" height=\"{}\">",
            base64(&p.bytes),
            p.width,
            p.height
        ));
    }
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title><style>\
         body{{margin:0;padding:16px;background:{bg};display:flex;flex-direction:column;\
         align-items:center;gap:16px}}\
         img{{max-width:100%;height:auto;box-shadow:0 1px 6px rgba(0,0,0,.35)}}\
         </style></head><body>{body}</body></html>",
        escape(title)
    )
}

/// Standard base64 with padding.
fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16
            | u32::from(*c.get(1).unwrap_or(&0)) << 8
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A `pages`-page PDF (200 × 100 pt, a red square on each), written by
/// hand (for tests and fixtures).
#[doc(hidden)]
pub fn demo_pdf(pages: usize) -> Vec<u8> {
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            (0..pages)
                .map(|i| format!("{} 0 R", 3 + i))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    ];
    let content = 3 + pages;
    for _ in 0..pages {
        objs.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents {content} 0 R >>"
        ));
    }
    let stream = "1 0 0 rg 10 10 50 50 re f";
    objs.push(format!(
        "<< /Length {} >>\nstream\n{stream}\nendstream",
        stream.len()
    ));
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        out.extend(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// A `w` × `h` PNG (for tests and fixtures).
#[doc(hidden)]
pub fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([200, 60, 40]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(t: &str, data: Vec<u8>) -> ToolMedia {
        ToolMedia {
            media_type: t.into(),
            name: "x".into(),
            data,
        }
    }

    #[test]
    fn kinds() {
        assert_eq!(kind("image/png"), Some(Kind::Picture));
        assert_eq!(kind("image/svg+xml"), Some(Kind::Picture));
        assert_eq!(kind("application/pdf"), Some(Kind::Pdf));
        assert_eq!(kind("text/html"), Some(Kind::Html));
        assert_eq!(kind("application/zip"), None);
    }

    #[test]
    fn fit_scales_down_only() {
        assert_eq!(fit(100, 50, MAX_W, MAX_H), (100., 50.));
        assert_eq!(fit(960, 100, 480., 260.), (480., 50.));
        assert_eq!(fit(100, 520, 480., 260.), (50., 260.));
    }

    #[test]
    fn pictures_are_probed() {
        let Prepared::Picture(p) = prepare(&media("image/png", png(30, 20))).unwrap() else {
            panic!()
        };
        assert_eq!(
            (p.width, p.height, p.format),
            (30, 20, gpui::ImageFormat::Png)
        );
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="10"/>"#;
        let Prepared::Picture(p) = prepare(&media("image/svg+xml", svg.to_vec())).unwrap() else {
            panic!()
        };
        assert_eq!((p.width, p.height), (40, 10));
        assert!(prepare(&media("image/png", b"nope".to_vec())).is_err());
    }

    #[test]
    fn pdf_pages_are_drawn() {
        let (pages, total) = pdf_pages(&demo_pdf(8), MAX_PDF_PAGES).unwrap();
        assert_eq!(total, 8);
        assert_eq!(pages.len(), MAX_PDF_PAGES);
        assert_eq!((pages[0].width, pages[0].height), (1200, 600));
        let img = image::load_from_memory(&pages[0].bytes).unwrap().to_rgb8();
        // The red square (PDF y goes up: 10..60 from the bottom of 100).
        let s = 1200. / 200.;
        assert_eq!(
            img.get_pixel((30. * s) as u32, ((100. - 30.) * s) as u32).0,
            [255, 0, 0]
        );
        assert_eq!(img.get_pixel(1100, 50).0, [255, 255, 255]);
        assert!(pdf_pages(b"%PDF-1.4 garbage", 2).is_err());
        assert!(pdf_pages(b"", 2).is_err());
    }

    #[test]
    fn gallery_pages_inline_their_pictures() {
        let Prepared::Picture(p) = prepare(&media("image/png", png(2, 2))).unwrap() else {
            panic!()
        };
        let page = gallery_page("a<b>.png", &[p], "#111");
        assert!(page.contains("<title>a&lt;b&gt;.png</title>"));
        assert!(page.contains("src=\"data:image/png;base64,iVBOR"));
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"a"), "YQ==");
    }
}
