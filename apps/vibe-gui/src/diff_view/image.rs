//! Image viewer logic: which paths are images, which sides exist, swipe
//! math, labels, and probing bytes (format + size, via the `image`
//! crate and usvg) before handing them to gpui's `img`, which decodes and
//! caches them off the main thread.

use std::io::Cursor;

use anyhow::{Context as _, Result, bail};
use vibe_proto::FileStatus;

use crate::logic::files::{size_label, split_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Raster,
    Svg,
}

/// Image kind by extension (png, jpg/jpeg, gif, webp, bmp, ico, svg),
/// case-insensitive; `None` for anything else.
pub fn image_kind(path: &str) -> Option<ImageKind> {
    let (_, name) = split_path(path);
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" => Some(ImageKind::Raster),
        "svg" => Some(ImageKind::Svg),
        _ => None,
    }
}

/// `(before, after)`: which sides of a changed file exist.
pub fn sides(status: &FileStatus) -> (bool, bool) {
    match status {
        FileStatus::Added | FileStatus::Untracked => (false, true),
        FileStatus::Deleted => (true, false),
        FileStatus::Modified | FileStatus::Renamed { .. } => (true, true),
    }
}

/// Swipe divider position as a fraction of the area's width for a pointer
/// at `x`, clamped to `0..=1` (a zero-width area gives 0.5).
pub fn swipe_fraction(x: f32, left: f32, width: f32) -> f32 {
    if width <= 0.0 || !x.is_finite() {
        return 0.5;
    }
    ((x - left) / width).clamp(0.0, 1.0)
}

/// `"640 × 480 px · 12.5 KB"`.
pub fn info_label(width: u32, height: u32, bytes: u64) -> String {
    format!("{width} × {height} px · {}", size_label(bytes))
}

/// Images with more pixels than this are not previewed (decoding one
/// would take hundreds of megabytes).
pub const MAX_PIXELS: u64 = 50_000_000;

/// `Err("Image too large to preview (W × H px)")` above [`MAX_PIXELS`].
pub fn check_pixels(width: u32, height: u32) -> Result<()> {
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        bail!("Image too large to preview ({width} × {height} px)");
    }
    Ok(())
}

/// usvg options that never read files: an `<image href="/etc/...">` in a
/// changed SVG must not make the GUI open local paths. Inline `data:`
/// images still work.
fn svg_options() -> usvg::Options<'static> {
    usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    }
}

/// SVGs are rasterized at most this big on their longer side.
const SVG_MAX_SIDE: f32 = 4096.0;

/// [`probe`], plus the bytes to hand to `gpui::Image`: raster images as
/// they are; SVGs rasterized here to PNG with [`svg_options`] (gpui's own
/// SVG renderer would resolve file hrefs).
pub fn prepare(bytes: Vec<u8>, kind: ImageKind) -> Result<(Probed, Vec<u8>)> {
    let probed = probe(&bytes, kind)?;
    if kind == ImageKind::Raster {
        return Ok((probed, bytes));
    }
    let tree = usvg::Tree::from_data(&bytes, &svg_options()).context("invalid SVG")?;
    let size = tree.size();
    let scale = (SVG_MAX_SIDE / size.width().max(size.height())).min(1.0);
    let (w, h) = (
        (size.width() * scale).round().max(1.0),
        (size.height() * scale).round().max(1.0),
    );
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(w as u32, h as u32).context("SVG too large to render")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(w / size.width(), h / size.height()),
        &mut pixmap.as_mut(),
    );
    let (pw, ph) = (pixmap.width(), pixmap.height());
    let mut data = pixmap.take();
    // Premultiplied → straight alpha.
    for px in data.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let img = image::RgbaImage::from_raw(pw, ph, data).context("bad SVG raster")?;
    let mut png = Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .context("encoding the SVG raster")?;
    Ok((
        Probed {
            format: gpui::ImageFormat::Png,
            ..probed
        },
        png.into_inner(),
    ))
}

/// What [`probe`] learned about an image's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probed {
    /// How gpui should decode it (`gpui::Image::from_bytes`).
    pub format: gpui::ImageFormat,
    /// Intrinsic size in pixels (an SVG's declared size, rounded).
    pub width: u32,
    pub height: u32,
}

/// Check that `bytes` are a readable image and read its format and size
/// (without decoding the pixels; gpui decodes when it paints). Refuses
/// images above [`MAX_PIXELS`] before anything is decoded. Raster
/// formats are sniffed from the content, so a mislabeled extension still
/// works. Blocking work for big SVGs: run it on the background executor.
pub fn probe(bytes: &[u8], kind: ImageKind) -> Result<Probed> {
    match kind {
        ImageKind::Svg => {
            let tree = usvg::Tree::from_data(bytes, &svg_options()).context("invalid SVG")?;
            let size = tree.size();
            let (width, height) = (
                size.width().round().max(1.0) as u32,
                size.height().round().max(1.0) as u32,
            );
            check_pixels(width, height)?;
            Ok(Probed {
                format: gpui::ImageFormat::Svg,
                width,
                height,
            })
        }
        ImageKind::Raster => {
            let fmt = image::guess_format(bytes).context("not a readable image")?;
            let format = match fmt {
                image::ImageFormat::Png => gpui::ImageFormat::Png,
                image::ImageFormat::Jpeg => gpui::ImageFormat::Jpeg,
                image::ImageFormat::Gif => gpui::ImageFormat::Gif,
                image::ImageFormat::WebP => gpui::ImageFormat::Webp,
                image::ImageFormat::Bmp => gpui::ImageFormat::Bmp,
                image::ImageFormat::Ico => gpui::ImageFormat::Ico,
                image::ImageFormat::Tiff => gpui::ImageFormat::Tiff,
                other => bail!("unsupported image format {other:?}"),
            };
            let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), fmt)
                .into_dimensions()
                .context("not a readable image")?;
            if width == 0 || height == 0 {
                bail!("empty image");
            }
            check_pixels(width, height)?;
            Ok(Probed {
                format,
                width,
                height,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_kinds_by_extension() {
        for p in [
            "a.png", "b/c.JPG", "x.jpeg", "y.gif", "z.webp", "q.bmp", "fav.ico",
        ] {
            assert_eq!(image_kind(p), Some(ImageKind::Raster), "{p}");
        }
        assert_eq!(image_kind("logo.SVG"), Some(ImageKind::Svg));
        for p in [
            "main.rs",
            "png",
            "dir.png/file",
            "Makefile",
            "a.png.txt",
            "",
        ] {
            assert_eq!(image_kind(p), None, "{p}");
        }
    }

    #[test]
    fn sides_by_status() {
        assert_eq!(sides(&FileStatus::Added), (false, true));
        assert_eq!(sides(&FileStatus::Untracked), (false, true));
        assert_eq!(sides(&FileStatus::Deleted), (true, false));
        assert_eq!(sides(&FileStatus::Modified), (true, true));
        assert_eq!(
            sides(&FileStatus::Renamed { from: "a".into() }),
            (true, true)
        );
    }

    #[test]
    fn swipe_math_clamps() {
        assert_eq!(swipe_fraction(150.0, 100.0, 200.0), 0.25);
        assert_eq!(swipe_fraction(50.0, 100.0, 200.0), 0.0);
        assert_eq!(swipe_fraction(500.0, 100.0, 200.0), 1.0);
        assert_eq!(swipe_fraction(150.0, 100.0, 0.0), 0.5);
        assert_eq!(swipe_fraction(f32::NAN, 100.0, 10.0), 0.5);
    }

    #[test]
    fn labels() {
        assert_eq!(info_label(64, 32, 2048), "64 × 32 px · 2.0 KB");
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn probes_png() {
        let p = probe(&png(3, 2, [10, 20, 30, 255]), ImageKind::Raster).unwrap();
        assert_eq!(
            p,
            Probed {
                format: gpui::ImageFormat::Png,
                width: 3,
                height: 2
            }
        );
    }

    #[test]
    fn probes_svg() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
            <rect width="20" height="10" fill="#ff0000"/></svg>"##;
        let p = probe(svg, ImageKind::Svg).unwrap();
        assert_eq!(
            (p.format, p.width, p.height),
            (gpui::ImageFormat::Svg, 20, 10)
        );
    }

    #[test]
    fn huge_images_are_refused_from_their_header() {
        assert!(check_pixels(7_000, 7_000).is_ok());
        let e = check_pixels(10_000, 10_000).unwrap_err().to_string();
        assert_eq!(e, "Image too large to preview (10000 × 10000 px)");
        // A real PNG header claiming 20000×20000: refused without decoding.
        let mut png = png(1, 1, [0, 0, 0, 255]);
        png[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        // Fix the IHDR chunk's CRC (over type + data, bytes 12..29).
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let e = probe(&png, ImageKind::Raster).unwrap_err().to_string();
        assert!(e.contains("too large to preview"), "{e}");
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="9000"/>"#;
        assert!(probe(svg, ImageKind::Svg).is_err());
    }

    #[test]
    fn svgs_are_rasterized_without_reading_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret.png");
        std::fs::write(&secret, png(4, 4, [255, 0, 0, 255])).unwrap();
        let svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="4" height="4"><image width="4" height="4" xlink:href="{}"/></svg>"##,
            secret.display()
        );
        let (p, bytes) = prepare(svg.into_bytes(), ImageKind::Svg).unwrap();
        assert_eq!(
            (p.format, p.width, p.height),
            (gpui::ImageFormat::Png, 4, 4)
        );
        let img = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert!(
            img.pixels().all(|px| px.0[3] == 0),
            "the referenced file must not be drawn"
        );
        // Inline shapes do render.
        let red = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2" fill="#ff0000"/></svg>"##;
        let (_, bytes) = prepare(red.to_vec(), ImageKind::Svg).unwrap();
        let img = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        // Raster bytes pass through untouched.
        let raw = png(2, 2, [1, 2, 3, 255]);
        assert_eq!(prepare(raw.clone(), ImageKind::Raster).unwrap().1, raw);
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(probe(b"nope", ImageKind::Raster).is_err());
        assert!(probe(b"<svg", ImageKind::Svg).is_err());
        // A PNG signature with a truncated body.
        let mut bad = png(3, 2, [0, 0, 0, 255]);
        bad.truncate(12);
        assert!(probe(&bad, ImageKind::Raster).is_err());
    }
}
