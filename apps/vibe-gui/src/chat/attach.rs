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

/// A file name safe in any worktree: path separators, control and
/// Windows-reserved characters become `_`, leading dots are dropped, at
/// most 100 characters (the extension kept).
pub fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut s: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    if s.is_empty() {
        s = "file".into();
    }
    if s.chars().count() > 100 {
        let (stem, ext) = match s.rfind('.') {
            Some(i) if s.len() - i <= 10 => (&s[..i], &s[i..]),
            _ => (s.as_str(), ""),
        };
        let keep = 100 - ext.chars().count();
        s = stem.chars().take(keep).collect::<String>() + ext;
    }
    s
}

/// The upload path for `name`: under [`ATTACH_DIR`], prefixed with `stamp`
/// (e.g. a time-based id) so attachments of different messages never
/// overwrite each other.
pub fn upload_path(stamp: &str, name: &str) -> String {
    format!("{ATTACH_DIR}/{stamp}-{}", sanitize_name(name))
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
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("C:\\Users\\me\\shot 1.png"), "shot 1.png");
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name(".env"), "env");
        assert_eq!(sanitize_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(sanitize_name("..."), "file");
        let long = format!("{}.tar.gz", "n".repeat(300));
        let s = sanitize_name(&long);
        assert_eq!(s.chars().count(), 100);
        assert!(s.ends_with(".gz"));
    }

    #[test]
    fn upload_paths() {
        assert_eq!(upload_path("k3", "../x.log"), ".vibe/attachments/k3-x.log");
        assert_eq!(pasted_name(2, "image/jpeg"), "pasted-2.jpg");
        assert_eq!(pasted_name(1, "image/png"), "pasted-1.png");
    }
}
