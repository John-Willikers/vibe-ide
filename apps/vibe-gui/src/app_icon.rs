//! The window icon. gpui only honours `WindowOptions::icon` on X11; Windows
//! takes it from the exe's icon resource (build.rs) and macOS from the app
//! bundle's .icns, so elsewhere this is `None`.

use std::sync::Arc;

/// The 128px app icon (assets/icon/vibe-ide.svg rendered by
/// scripts/gen-icons.sh).
const PNG_128: &[u8] = include_bytes!("../../../assets/icon/png/vibe-ide-128.png");

/// The icon for `WindowOptions::icon`, decoded once per window.
pub fn window_icon() -> Option<Arc<image::RgbaImage>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    image::load_from_memory_with_format(PNG_128, image::ImageFormat::Png)
        .map(|img| Arc::new(img.into_rgba8()))
        .map_err(|e| log::warn!("window icon: {e}"))
        .ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_png_decodes() {
        let img = image::load_from_memory(super::PNG_128).unwrap();
        assert_eq!((img.width(), img.height()), (128, 128));
    }
}
