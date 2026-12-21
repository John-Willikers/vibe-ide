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
/// (without decoding the pixels; gpui decodes when it paints). Raster
/// formats are sniffed from the content, so a mislabeled extension still
/// works. Blocking work for big SVGs: run it on the background executor.
pub fn probe(bytes: &[u8], kind: ImageKind) -> Result<Probed> {
    match kind {
        ImageKind::Svg => {
            let tree =
                usvg::Tree::from_data(bytes, &usvg::Options::default()).context("invalid SVG")?;
            let size = tree.size();
            Ok(Probed {
                format: gpui::ImageFormat::Svg,
                width: size.width().round().max(1.0) as u32,
                height: size.height().round().max(1.0) as u32,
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
    fn garbage_is_an_error() {
        assert!(probe(b"nope", ImageKind::Raster).is_err());
        assert!(probe(b"<svg", ImageKind::Svg).is_err());
        // A PNG signature with a truncated body.
        let mut bad = png(3, 2, [0, 0, 0, 255]);
        bad.truncate(12);
        assert!(probe(&bad, ImageKind::Raster).is_err());
    }
}
