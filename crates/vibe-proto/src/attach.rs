//! Attachment rules shared by the daemon and its clients, so both sides
//! agree on what is sent inline, how files are named, and the limits.
//!
//! Images Claude can see (PNG, JPEG, GIF, WebP) up to
//! [`MAX_INLINE_IMAGE`] go inline as [`ContentBlock::Image`] blocks.
//! Everything else up to [`MAX_ATTACHMENT`] is written into the session
//! worktree under [`ATTACHMENTS_DIR`] and sent as a [`ContentBlock::File`]
//! block (the agent reads it from there).

use crate::ContentBlock;

/// Largest image sent inline as an `Image` block.
pub const MAX_INLINE_IMAGE: usize = 5 << 20;
/// Largest attachment file (the daemon's `UploadFile` limit).
pub const MAX_ATTACHMENT: usize = 8 << 20;
/// Most attachments on one message or idea.
pub const MAX_ATTACHMENTS: usize = 10;
/// Longest attachment file name, in bytes.
pub const MAX_ATTACHMENT_NAME: usize = 200;
/// Worktree folder for attachments (the daemon keeps `.vibe/` out of git).
pub const ATTACHMENTS_DIR: &str = ".vibe/attachments";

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

/// Whether an attachment of `size` bytes with this (sniffed) image media
/// type goes inline as an `Image` block rather than as a `File`.
pub fn sends_inline(media_type: Option<&str>, size: u64) -> bool {
    media_type.is_some() && size <= MAX_INLINE_IMAGE as u64
}

/// The block for an attachment: `Image` with `bytes` when
/// [`sends_inline`], else a `File` naming `<ATTACHMENTS_DIR>/<name>`.
pub fn attachment_block(name: &str, media_type: Option<&str>, bytes: Vec<u8>) -> ContentBlock {
    match media_type {
        Some(mt) if sends_inline(Some(mt), bytes.len() as u64) => ContentBlock::Image {
            media_type: mt.to_string(),
            data: bytes,
        },
        _ => ContentBlock::File {
            name: name.to_string(),
            path: format!("{ATTACHMENTS_DIR}/{name}"),
        },
    }
}

/// A safe file name: control characters (newlines included) dropped, path
/// separators made `_`, surrounding whitespace and leading dots dropped
/// (so never `.`, `..` or hidden), at most [`MAX_ATTACHMENT_NAME`] bytes
/// with an extension of up to 32 bytes kept. Unchanged if already clean.
pub fn sanitize_attachment_name(name: &str) -> String {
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
    if cleaned.len() <= MAX_ATTACHMENT_NAME {
        return cleaned.to_string();
    }
    let (stem, ext) = split_ext(cleaned);
    let mut end = MAX_ATTACHMENT_NAME - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
}

/// `name` (already sanitized) made unique among `taken`: `shot.png`,
/// then `shot-2.png`, `shot-3.png`, ... (the numbering pasted images get).
pub fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    (2..)
        .map(|n| sanitize_attachment_name(&format!("{stem}-{n}{ext}")))
        .find(|candidate| !taken(candidate))
        .expect("an unbounded range finds a free name")
}

/// `(stem, ".ext")`, the extension only when short and not the whole name.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 32 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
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
        assert_eq!(sniff_image(b"BM......"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[test]
    fn blocks_by_type_and_size() {
        assert_eq!(
            attachment_block("a.png", Some("image/png"), PNG.to_vec()),
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: PNG.to_vec()
            }
        );
        let big = vec![0u8; MAX_INLINE_IMAGE + 1];
        assert_eq!(
            attachment_block("big.png", Some("image/png"), big),
            ContentBlock::File {
                name: "big.png".into(),
                path: ".vibe/attachments/big.png".into()
            }
        );
        assert!(matches!(
            attachment_block("n.txt", None, b"hi".to_vec()),
            ContentBlock::File { .. }
        ));
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_attachment_name("a\nb\r\tc.txt"), "abc.txt");
        assert_eq!(sanitize_attachment_name("..\\x"), "_x");
        assert_eq!(
            sanitize_attachment_name("../../etc/passwd"),
            "_.._etc_passwd"
        );
        assert_eq!(sanitize_attachment_name(".env"), "env");
        assert_eq!(sanitize_attachment_name(".."), "attachment");
        assert_eq!(sanitize_attachment_name(" "), "attachment");
        let long = format!("{}.tar.gz", "n".repeat(300));
        let s = sanitize_attachment_name(&long);
        assert_eq!(s.len(), MAX_ATTACHMENT_NAME);
        assert!(s.ends_with(".gz"));
        assert_eq!(sanitize_attachment_name(&s), s, "idempotent");
    }

    #[test]
    fn names_are_made_unique() {
        let taken = ["shot.png", "shot-2.png", "README"];
        let t = |n: &str| taken.contains(&n);
        assert_eq!(unique_name("new.png", t), "new.png");
        assert_eq!(unique_name("shot.png", t), "shot-3.png");
        assert_eq!(unique_name("README", t), "README-2");
    }
}
