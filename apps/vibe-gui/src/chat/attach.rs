//! Composer attachments: what may be sent and how.
//!
//! Images Claude can see (PNG, JPEG, GIF, WebP) up to [`MAX_INLINE_IMAGE`]
//! go inline as `Image` blocks. Everything else up to [`MAX_UPLOAD`] is
//! uploaded into the session worktree under [`ATTACH_DIR`] and sent as a
//! `File` block (the agent reads it from there).

/// Largest image sent inline (the daemon's limit).
pub const MAX_INLINE_IMAGE: usize = 5 << 20;
/// Largest file uploaded (the daemon's `UploadFile` limit).
pub const MAX_UPLOAD: usize = 8 << 20;
/// Most attachments on one message.
pub const MAX_ATTACHMENTS: usize = 10;
/// Worktree folder for uploads (the daemon keeps `.vibe/` out of git).
pub const ATTACH_DIR: &str = ".vibe/attachments";

/// How an attachment is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// An `Image` block with this media type.
    Inline { media_type: &'static str },
    /// `UploadFile`, then a `File` block. `image`: a picture too large to
    /// inline (still shown as a thumbnail in the composer).
    Upload { image: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttachError {
    #[error("{name} is empty")]
    Empty { name: String },
    #[error("{name} is too large ({size}; the limit is 8 MB)")]
    TooLarge { name: String, size: String },
    #[error("at most {MAX_ATTACHMENTS} attachments per message")]
    TooMany,
}

/// The image media type of `bytes`, from its signature (only the formats
/// Claude accepts).
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// An image in a format Claude doesn't take (BMP from the Windows
/// clipboard, TIFF, ...) as PNG; `None` when it can't be decoded.
pub fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// Longest side of a thumbnail, in pixels.
pub const THUMB_MAX: u32 = 256;

/// A PNG thumbnail of an image, at most `max` pixels on its longer side
/// (small images keep their size); `None` when it can't be decoded.
pub fn thumbnail_png(bytes: &[u8], max: u32) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width() > max || img.height() > max {
        img.thumbnail(max, max)
    } else {
        img
    };
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// How to send `bytes` named `name`, or why not.
pub fn plan(name: &str, bytes: &[u8]) -> Result<Plan, AttachError> {
    if bytes.is_empty() {
        return Err(AttachError::Empty { name: name.into() });
    }
    let image = sniff_image(bytes);
    match image {
        Some(media_type) if bytes.len() <= MAX_INLINE_IMAGE => Ok(Plan::Inline { media_type }),
        _ if bytes.len() > MAX_UPLOAD => Err(AttachError::TooLarge {
            name: name.into(),
            size: crate::logic::files::size_label(bytes.len() as u64),
        }),
        _ => Ok(Plan::Upload {
            image: image.is_some(),
        }),
    }
}

/// Whether another attachment fits on the message.
pub fn check_count(current: usize) -> Result<(), AttachError> {
    if current >= MAX_ATTACHMENTS {
        Err(AttachError::TooMany)
    } else {
        Ok(())
    }
}

/// Longest attachment file name the daemon keeps, in bytes.
pub const MAX_NAME_BYTES: usize = 200;

/// The base name of `name` (a dropped or picked path may carry folders).
pub fn base_name(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

/// The daemon's attachment name rule (`vibed::files::sanitize_attachment_name`),
/// so the `File` block names the file the daemon really wrote: control
/// characters dropped, `/` and `\` made `_`, surrounding whitespace and
/// leading dots dropped, at most [`MAX_NAME_BYTES`] bytes (cut on a
/// character boundary) with an extension of up to 32 bytes kept.
pub fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let cleaned = if cleaned.is_empty() {
        "attachment"
    } else {
        cleaned
    };
    if cleaned.len() <= MAX_NAME_BYTES {
        return cleaned.to_string();
    }
    let (stem, ext) = match cleaned.rfind('.') {
        Some(i) if i > 0 && cleaned.len() - i <= 32 => (&cleaned[..i], &cleaned[i..]),
        _ => (cleaned, ""),
    };
    let mut end = MAX_NAME_BYTES - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
}

/// The upload path for `name`: under [`ATTACH_DIR`], prefixed with `stamp`
/// (e.g. a time-based id) so attachments of different messages never
/// overwrite each other. The whole file name goes through
/// [`sanitize_name`], so the daemon keeps it as is.
pub fn upload_path(stamp: &str, name: &str) -> String {
    format!(
        "{ATTACH_DIR}/{}",
        sanitize_name(&format!("{stamp}-{}", base_name(name)))
    )
}

/// The name for a pasted image: `pasted-<n>.<ext>`.
pub fn pasted_name(n: usize, media_type: &str) -> String {
    let ext = match media_type {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    format!("pasted-{n}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n....";

    #[test]
    fn sniffs_the_accepted_formats() {
        assert_eq!(sniff_image(PNG), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"BM......"), None); // BMP: not for Claude
        assert_eq!(sniff_image(b"<svg"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[test]
    fn thumbnails_are_small() {
        let img = image::RgbImage::from_pixel(1000, 500, image::Rgb([1, 2, 3]));
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let t = thumbnail_png(&png.into_inner(), THUMB_MAX).unwrap();
        let t = image::load_from_memory(&t).unwrap();
        assert_eq!((t.width(), t.height()), (256, 128));
        assert_eq!(thumbnail_png(b"nope", THUMB_MAX), None);
    }

    #[test]
    fn bmp_pastes_become_png() {
        let img = image::RgbImage::from_pixel(4, 3, image::Rgb([10, 20, 30]));
        let mut bmp = std::io::Cursor::new(Vec::new());
        img.write_to(&mut bmp, image::ImageFormat::Bmp).unwrap();
        let bmp = bmp.into_inner();
        assert_eq!(sniff_image(&bmp), None);
        let png = to_png(&bmp).unwrap();
        assert_eq!(sniff_image(&png), Some("image/png"));
        assert_eq!(image::load_from_memory(&png).unwrap().width(), 4);
        assert_eq!(to_png(b"not an image"), None);
    }

    #[test]
    fn plans_by_type_and_size() {
        assert_eq!(
            plan("a.png", PNG),
            Ok(Plan::Inline {
                media_type: "image/png"
            })
        );
        let mut big = PNG.to_vec();
        big.resize(MAX_INLINE_IMAGE + 1, 0);
        assert_eq!(plan("big.png", &big), Ok(Plan::Upload { image: true }));
        assert_eq!(plan("notes.md", b"# hi"), Ok(Plan::Upload { image: false }));
        let huge = vec![1u8; MAX_UPLOAD + 1];
        assert!(matches!(
            plan("huge.bin", &huge),
            Err(AttachError::TooLarge { .. })
        ));
        assert_eq!(
            plan("e.txt", b""),
            Err(AttachError::Empty {
                name: "e.txt".into()
            })
        );
        // Exactly at the limits is fine.
        assert!(plan("ok.bin", &vec![1u8; MAX_UPLOAD]).is_ok());
    }

    #[test]
    fn limits_the_count() {
        assert!(check_count(MAX_ATTACHMENTS - 1).is_ok());
        assert_eq!(check_count(MAX_ATTACHMENTS), Err(AttachError::TooMany));
    }

    #[test]
    fn names_are_sanitized_like_the_daemon() {
        assert_eq!(base_name("C:\\Users\\me\\shot 1.png"), "shot 1.png");
        assert_eq!(base_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name(".env"), "env");
        assert_eq!(sanitize_name("a/b\\c.txt"), "a_b_c.txt");
        assert_eq!(sanitize_name("line\nbreak.txt"), "linebreak.txt");
        assert_eq!(sanitize_name(" ..."), "attachment");
        assert_eq!(sanitize_name("a<b>:c?.txt"), "a<b>:c?.txt");
        let long = format!("{}.tar.gz", "n".repeat(300));
        let s = sanitize_name(&long);
        assert_eq!(s.len(), MAX_NAME_BYTES);
        assert!(s.ends_with(".gz"));
    }

    #[test]
    fn long_non_ascii_names_are_cut_on_a_char_boundary() {
        // 3-byte characters: the 196 bytes left for the stem are no boundary.
        let long = format!("{}.png", "日本語".repeat(40));
        let s = sanitize_name(&long);
        assert!(s.len() <= MAX_NAME_BYTES, "{}", s.len());
        assert!(s.ends_with(".png"));
        // 196 bytes of stem room, cut back to 195 (65 characters).
        assert_eq!(s.len(), 199);
        // Idempotent: the daemon keeps what we send.
        assert_eq!(sanitize_name(&s), s);
        let path = upload_path("k3", &long);
        let name = path.strip_prefix(".vibe/attachments/").unwrap();
        assert_eq!(sanitize_name(name), name);
        assert!(name.len() <= MAX_NAME_BYTES && name.starts_with("k3-"));
    }

    #[test]
    fn upload_paths() {
        assert_eq!(upload_path("k3", "../x.log"), ".vibe/attachments/k3-x.log");
        assert_eq!(pasted_name(2, "image/jpeg"), "pasted-2.jpg");
        assert_eq!(pasted_name(1, "image/png"), "pasted-1.png");
    }
}
