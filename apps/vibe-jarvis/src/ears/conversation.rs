//! Conversation mode: "hey Jarvis" (or the hotkey, or a reply after he
//! spoke up) opens a conversation; while it's open everything the user
//! says is taken without the wake word (still checked against the
//! voiceprint, and ignored when it's clearly said to someone else). It
//! closes when the user dismisses him, when the brain says it's done
//! ([`END`] in its reply), or after a quiet spell
//! ([`vibe_client::jarvis::EarsSettings::conversation_idle_secs`]).

/// The marker the brain ends a reply with when the conversation is done
/// (the system prompt says when).
pub const END: &str = "<end/>";

/// Why a conversation closed (for the debug log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// "Fuck off", "that's all", "later Jarvis".
    Dismissed,
    /// The brain said the request is handled ([`END`]).
    BrainEnded,
    /// Nothing from the user for a while after he finished talking.
    Idle,
    /// "Go quiet for an hour" (or the panel's mute).
    Muted,
    /// The microphone went.
    MicLost,
    /// Learning the user's voice.
    Enrolling,
    /// The ears were turned off.
    Off,
}

impl Close {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dismissed => "dismissed",
            Self::BrainEnded => "the brain ended it",
            Self::Idle => "idle",
            Self::Muted => "muted",
            Self::MicLost => "the microphone went",
            Self::Enrolling => "learning your voice",
            Self::Off => "the ears are off",
        }
    }
}

/// `text` without the brain's [`END`] marker (anywhere in it: it should
/// be last, but a model may put it in the spoken part), and whether it
/// was there.
pub fn take_end(text: &str) -> (String, bool) {
    // `<end/>`, or `<end />` as a model may write it.
    const FORMS: [&str; 2] = [END, "<end />"];
    if !FORMS.iter().any(|f| text.contains(f)) {
        return (text.to_string(), false);
    }
    let cleaned = FORMS.iter().fold(text.to_string(), |t, f| t.replace(f, ""));
    // The marker on a line of its own leaves a blank line behind.
    let cleaned = cleaned.trim_end().to_string();
    (cleaned, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_marker_comes_off() {
        assert_eq!(
            take_end("<spoken>Done, boss.</spoken>\n\nAll merged.\n<end/>"),
            ("<spoken>Done, boss.</spoken>\n\nAll merged.".into(), true)
        );
        assert_eq!(
            take_end("<spoken>Done, boss.<end/></spoken>"),
            ("<spoken>Done, boss.</spoken>".into(), true)
        );
        assert_eq!(take_end("All set.\n<end />"), ("All set.".into(), true));
        assert_eq!(take_end("Still here."), ("Still here.".into(), false));
    }
}
