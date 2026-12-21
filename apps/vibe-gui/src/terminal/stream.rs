//! Ordering of one session's PTY byte stream by offset.
//!
//! The daemon tags every `PtyData` frame with the session-stream offset of
//! its first byte. Frames can repeat bytes already applied (a replay after
//! a re-`Attach`, or a lag recovery) or skip ahead (bytes lost to a lag the
//! daemon could not bridge). [`StreamState`] decides per chunk what to
//! apply; a gap asks the caller to re-`Attach` from [`StreamState::next`].

use std::time::Duration;

/// First retry delay of a failed `Attach`.
pub const ATTACH_RETRY_MIN: Duration = Duration::from_millis(250);
/// Longest delay between `Attach` retries.
pub const ATTACH_RETRY_MAX: Duration = Duration::from_secs(4);

/// Delay before retry number `attempt` (0-based) of a failed `Attach`:
/// 250 ms, doubling, capped at 4 s.
pub fn attach_backoff(attempt: u32) -> Duration {
    ATTACH_RETRY_MIN
        .saturating_mul(1u32 << attempt.min(16))
        .min(ATTACH_RETRY_MAX)
}

/// Fed to the client terminal when the agent restarts (unless a snapshot
/// replaces the screen anyway): the old process's input modes must not
/// leak into the new one. Leaves the alternate screen, pops every kitty
/// keyboard flag, turns off mouse reporting (all modes and encodings),
/// focus reports, bracketed paste and application cursor/keypad, and
/// shows the cursor.
pub const RESTART_MODE_RESET: &[u8] = b"\x1b[?1049l\x1b[<65535u\
\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\
\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h";

/// What to do with one incoming chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accept {
    /// Feed `bytes[skip..]` to the terminal (skip > 0 trims an overlap).
    Apply { skip: usize },
    /// Nothing new (all bytes already applied), or a resync is pending.
    Drop,
    /// Bytes are missing before this chunk: re-`Attach` with
    /// `since_offset = Some(since)`. Later chunks are dropped until
    /// [`StreamState::on_attached`].
    Gap { since: u64 },
}

/// Per-terminal stream position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamState {
    /// Offset of the next byte to apply; `None` before the first `Attached`.
    next: Option<u64>,
    /// A re-`Attach` is in flight: drop everything until its reply.
    resyncing: bool,
}

impl StreamState {
    /// Offset to resume from on a re-`Attach` (`None`: never attached, so
    /// attach from the daemon's choice).
    pub fn next(&self) -> Option<u64> {
        self.next
    }

    pub fn is_resyncing(&self) -> bool {
        self.resyncing
    }

    /// A re-`Attach` was sent (reconnect, restart, gap): drop stale chunks
    /// until its reply.
    pub fn begin_resync(&mut self) {
        self.resyncing = true;
    }

    /// An `Attached` (reply or unsolicited reset) said the following
    /// frames start at `replay_from`. With `reset` (a snapshot replaced
    /// the screen, or nothing was applied yet) the stream restarts there;
    /// otherwise bytes already applied are not applied again (a replay
    /// from before `next` is trimmed by [`accept`](Self::accept)).
    pub fn on_attached(&mut self, replay_from: u64, reset: bool) {
        self.next = match self.next {
            Some(n) if !reset => Some(n.max(replay_from)),
            _ => Some(replay_from),
        };
        self.resyncing = false;
    }

    /// Classify a chunk of `len` bytes at `offset`.
    pub fn accept(&mut self, offset: u64, len: usize) -> Accept {
        if self.resyncing {
            return Accept::Drop;
        }
        let end = offset + len as u64;
        let Some(next) = self.next else {
            self.next = Some(end);
            return Accept::Apply { skip: 0 };
        };
        if end <= next {
            Accept::Drop
        } else if offset <= next {
            self.next = Some(end);
            Accept::Apply {
                skip: (next - offset) as usize,
            }
        } else {
            self.resyncing = true;
            Accept::Gap { since: next }
        }
    }
}

#[cfg(test)]
mod tests {
    use vibe_term::{TermMode, TermModel};

    use super::*;

    #[test]
    fn attach_backoff_doubles_to_a_cap() {
        let ms: Vec<u128> = (0..8).map(|n| attach_backoff(n).as_millis()).collect();
        assert_eq!(ms, [250, 500, 1000, 2000, 4000, 4000, 4000, 4000]);
        assert_eq!(attach_backoff(u32::MAX), ATTACH_RETRY_MAX);
    }

    #[test]
    fn restart_reset_clears_input_modes() {
        let mut m = TermModel::new(80, 24, 100);
        // What a TUI like Claude Code turns on: alt screen, kitty flags,
        // SGR mouse with motion, focus reports, bracketed paste, DECCKM.
        m.feed(b"\x1b[?1049h\x1b[>1u\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?1h");
        let on = m.mode();
        for f in [
            TermMode::ALT_SCREEN,
            TermMode::DISAMBIGUATE_ESC_CODES,
            TermMode::MOUSE_MOTION,
            TermMode::SGR_MOUSE,
            TermMode::FOCUS_IN_OUT,
            TermMode::BRACKETED_PASTE,
            TermMode::APP_CURSOR,
        ] {
            assert!(on.contains(f), "{f:?} should be on");
        }
        m.feed(RESTART_MODE_RESET);
        let off = m.mode();
        assert!(!off.0.intersects(
            TermMode::ALT_SCREEN
                | TermMode::KITTY_KEYBOARD_PROTOCOL
                | TermMode::MOUSE_MODE
                | TermMode::SGR_MOUSE
                | TermMode::FOCUS_IN_OUT
                | TermMode::BRACKETED_PASTE
                | TermMode::APP_CURSOR
        ));
        assert!(off.contains(TermMode::SHOW_CURSOR));
    }

    fn attached(at: u64) -> StreamState {
        let mut s = StreamState::default();
        s.on_attached(at, true);
        s
    }

    #[test]
    fn in_order_chunks_apply_and_advance() {
        let mut s = attached(0);
        assert_eq!(s.accept(0, 5), Accept::Apply { skip: 0 });
        assert_eq!(s.accept(5, 3), Accept::Apply { skip: 0 });
        assert_eq!(s.next(), Some(8));
    }

    #[test]
    fn duplicates_drop_and_overlaps_trim() {
        let mut s = attached(10);
        assert_eq!(s.accept(4, 6), Accept::Drop, "ends exactly at next");
        assert_eq!(s.accept(0, 3), Accept::Drop);
        assert_eq!(s.accept(8, 6), Accept::Apply { skip: 2 });
        assert_eq!(s.next(), Some(14));
        assert_eq!(s.accept(14, 0), Accept::Drop, "empty chunk");
    }

    #[test]
    fn gap_requests_resync_and_drops_until_attached() {
        let mut s = attached(100);
        assert_eq!(s.accept(100, 10), Accept::Apply { skip: 0 });
        assert_eq!(s.accept(120, 5), Accept::Gap { since: 110 });
        assert!(s.is_resyncing());
        assert_eq!(s.accept(125, 5), Accept::Drop);
        assert_eq!(s.next(), Some(110), "resume point is unchanged");
        // The re-Attach replays from 110.
        s.on_attached(110, false);
        assert_eq!(s.accept(110, 20), Accept::Apply { skip: 0 });
        assert_eq!(s.next(), Some(130));
    }

    #[test]
    fn snapshot_reset_jumps_forward_and_drops_older_bytes() {
        let mut s = attached(0);
        assert_eq!(s.accept(0, 10), Accept::Apply { skip: 0 });
        // Unsolicited Attached after lag: snapshot, then output from 5000.
        s.on_attached(5000, true);
        assert_eq!(s.accept(10, 100), Accept::Drop, "pre-reset straggler");
        assert_eq!(s.accept(5000, 1), Accept::Apply { skip: 0 });
    }

    #[test]
    fn never_attached_accepts_and_tracks() {
        let mut s = StreamState::default();
        assert_eq!(s.next(), None);
        assert_eq!(s.accept(42, 8), Accept::Apply { skip: 0 });
        assert_eq!(s.next(), Some(50));
    }

    #[test]
    fn explicit_resync_drops_until_reply() {
        let mut s = attached(7);
        s.begin_resync();
        assert_eq!(s.accept(7, 3), Accept::Drop);
        s.on_attached(7, false);
        assert_eq!(s.accept(7, 3), Accept::Apply { skip: 0 });
    }

    #[test]
    fn replay_from_before_next_does_not_rewind() {
        let mut s = attached(0);
        assert_eq!(s.accept(0, 50), Accept::Apply { skip: 0 });
        // A re-Attach (since 30, sent earlier) replays from 30: keep 50.
        s.begin_resync();
        s.on_attached(30, false);
        assert_eq!(s.next(), Some(50));
        assert_eq!(s.accept(30, 30), Accept::Apply { skip: 20 });
        // A snapshot reset may move backwards too (fresh screen).
        s.on_attached(10, true);
        assert_eq!(s.next(), Some(10));
    }
}
