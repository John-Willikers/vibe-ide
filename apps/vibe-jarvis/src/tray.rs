//! The tray: what the user clicks. On Windows a notification-area icon
//! (plain Win32, see [`win`]) in three states (all good / a host down /
//! the brain down), with a menu: Ask Jarvis…, Open panel, Stop talking
//! (while he talks), Listen now (push-to-talk, also the global hotkey),
//! the voice's trouble (when he can't), Install Claude
//! Code… (while it's missing), Start with Windows, Quit. Toasts are the
//! icon's balloons. Elsewhere Jarvis runs headless ([`crate::ui::LogUi`]).
//!
//! The tray runs on the main thread and talks to the core (on tokio)
//! through [`Command`]s; the core answers through [`crate::ui::Ui`].

/// What the tray (or the pipe) asks the core to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// A typed question.
    Ask(String),
    /// Show the Jarvis panel in the GUI (starting the GUI if none runs).
    OpenPanel,
    /// Open a console running the official Claude Code installer.
    InstallClaude,
    /// Look for `claude` again (after installing it).
    RecheckClaude,
    /// Stop talking (a long brief), dropping what is queued.
    StopSpeaking,
    /// The panic stop's hotkey: a computer-use run stops at once.
    PanicStop,
    /// Push-to-talk: listen now, without the wake word.
    Listen,
    /// Learn the user's voice (the lines to read show in the panel).
    Enroll,
    /// Mute the wake word for this many minutes (0: unmute).
    Mute(u32),
    Quit,
}

/// The icon's colour while the microphone is gone: grey.
pub const MIC_LOST_RGB: [u8; 3] = [0x8c, 0x8c, 0x8c];

/// The icon's colour for a health state (RGB).
pub fn health_rgb(health: vibe_client::jarvis::Health) -> [u8; 3] {
    use vibe_client::jarvis::Health;
    match health {
        Health::Ok => [0x2e, 0xa0, 0x43],
        Health::HostDown => [0xd9, 0x8e, 0x04],
        Health::BrainDown => [0xcf, 0x22, 0x2e],
    }
}

/// A `size`×`size` BGRA image of the icon: a filled, anti-aliased disc
/// of `rgb` with a lighter core and a dark rim, transparent around it.
pub fn icon_pixels(size: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut px = vec![0u8; (size * size * 4) as usize];
    let c = (size as f32 - 1.0) / 2.0;
    let r = size as f32 / 2.0 - 1.0;
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let alpha = (r + 0.5 - d).clamp(0.0, 1.0);
            if alpha <= 0.0 {
                continue;
            }
            // Rim darker, centre lighter.
            let shade = if d > r - 1.5 {
                0.6
            } else if d < r * 0.35 {
                1.35
            } else {
                1.0
            };
            let ch = |v: u8| ((v as f32 * shade).min(255.0) * alpha) as u8;
            let i = ((y * size + x) * 4) as usize;
            // Premultiplied BGRA.
            px[i] = ch(rgb[2]);
            px[i + 1] = ch(rgb[1]);
            px[i + 2] = ch(rgb[0]);
            px[i + 3] = (alpha * 255.0) as u8;
        }
    }
    px
}

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_client::jarvis::Health;

    #[test]
    fn icons_are_discs_in_three_colours() {
        let px = icon_pixels(32, health_rgb(Health::Ok));
        assert_eq!(px.len(), 32 * 32 * 4);
        // Corners transparent, centre opaque.
        assert_eq!(px[3], 0);
        let mid = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(px[mid + 3], 255);
        assert_ne!(health_rgb(Health::Ok), health_rgb(Health::HostDown));
        assert_ne!(health_rgb(Health::HostDown), health_rgb(Health::BrainDown));
    }
}
