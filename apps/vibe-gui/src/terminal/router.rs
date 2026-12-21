//! Routes one connection's PTY channels to the terminal views of a
//! workspace, and owns what they share: the current [`Backend`] and the
//! connection generation.
//!
//! The `Attached` reply travels the request path while `PtyData` frames
//! travel the event stream, so the GUI can see a channel's first bytes
//! before the view learns its channel. [`Pending`] keeps such bytes until
//! the view binds the channel. Channels a view gave up are retired and
//! their stragglers dropped.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use gpui::{App, WeakEntity};
use vibe_proto::ServerMsg;

use super::view::TerminalView;
use crate::backend::Backend;
use crate::events::PtyChunk;

/// Most bytes held for one not-yet-bound channel; beyond that the oldest
/// are dropped (the view then sees a gap and re-attaches).
pub const PENDING_LIMIT: usize = 8 << 20;

/// Bytes that arrived for channels nobody has bound yet.
#[derive(Debug, Default)]
pub struct Pending {
    chunks: HashMap<u32, (VecDeque<PtyChunk>, usize)>,
    retired: HashSet<u32>,
}

impl Pending {
    /// Hold `chunks` for `channel` (unless it is retired).
    pub fn hold(&mut self, channel: u32, chunks: Vec<PtyChunk>) {
        if self.retired.contains(&channel) {
            return;
        }
        let (held, size) = self.chunks.entry(channel).or_default();
        for c in chunks {
            *size += c.bytes.len();
            held.push_back(c);
        }
        while *size > PENDING_LIMIT
            && let Some(old) = held.pop_front()
        {
            *size -= old.bytes.len();
        }
    }

    /// Take what was held for `channel` (now bound).
    pub fn take(&mut self, channel: u32) -> Vec<PtyChunk> {
        self.retired.remove(&channel);
        self.chunks
            .remove(&channel)
            .map(|(c, _)| c.into())
            .unwrap_or_default()
    }

    /// `channel` is no longer used: drop its bytes now and later.
    pub fn retire(&mut self, channel: u32) {
        self.chunks.remove(&channel);
        self.retired.insert(channel);
    }

    /// New connection: channel numbers start over.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.retired.clear();
    }

    #[cfg(test)]
    pub fn held_bytes(&self, channel: u32) -> usize {
        self.chunks.get(&channel).map_or(0, |(_, s)| *s)
    }
}

#[derive(Default)]
struct Inner {
    backend: Option<Backend>,
    generation: u64,
    channels: HashMap<u32, WeakEntity<TerminalView>>,
    views: HashMap<String, WeakEntity<TerminalView>>,
    pending: Pending,
    /// Last grid size any view laid out (all share the center panel), used
    /// to size a terminal before it is first shown.
    last_grid: Option<(u16, u16)>,
}

/// Shared by a workspace and its terminal views. Cheap to clone.
#[derive(Clone, Default)]
pub struct TerminalRouter(Rc<RefCell<Inner>>);

impl TerminalRouter {
    pub fn new(backend: Option<Backend>) -> Self {
        let r = Self::default();
        r.0.borrow_mut().backend = backend;
        r
    }

    pub fn backend(&self) -> Option<Backend> {
        self.0.borrow().backend.clone()
    }

    /// Bumped per connection; attach replies from an older one are stale.
    pub fn generation(&self) -> u64 {
        self.0.borrow().generation
    }

    /// The connection changed. Every view forgets its channel; with a new
    /// backend each re-attaches from its last offset.
    pub fn set_backend(&self, backend: Option<Backend>, cx: &mut App) {
        let views: Vec<_> = {
            let mut inner = self.0.borrow_mut();
            inner.backend = backend;
            inner.generation += 1;
            inner.channels.clear();
            inner.pending.clear();
            inner.views.values().cloned().collect()
        };
        for v in views {
            let _ = v.update(cx, |v, cx| v.on_connection_changed(cx));
        }
    }

    /// PTY output for `channel` (one batch, in order).
    pub fn dispatch(&self, channel: u32, chunks: Vec<PtyChunk>, cx: &mut App) {
        let target = {
            let mut inner = self.0.borrow_mut();
            match inner.channels.get(&channel).cloned() {
                Some(v) => v,
                None => {
                    inner.pending.hold(channel, chunks);
                    return;
                }
            }
        };
        let _ = target.update(cx, |v, cx| v.on_pty(channel, chunks, cx));
    }

    /// Unsolicited daemon messages: an `Attached` resets that session's
    /// stream (lag recovery with a snapshot). Route these before the same
    /// batch's PTY bytes: control events overtake PTY data, so any bytes
    /// still queued from before the reset are stale.
    pub fn on_server_msgs(&self, msgs: &[ServerMsg], cx: &mut App) {
        for msg in msgs {
            if let ServerMsg::Attached {
                session_id,
                channel,
                replay_from,
                snapshot,
            } = msg
            {
                let view = self.0.borrow().views.get(session_id).cloned();
                if let Some(v) = view {
                    let _ = v.update(cx, |v, cx| {
                        v.on_stream_reset(*channel, *replay_from, snapshot.as_deref(), cx)
                    });
                }
            }
        }
    }

    pub(super) fn register_view(&self, session_id: &str, view: WeakEntity<TerminalView>) {
        self.0
            .borrow_mut()
            .views
            .insert(session_id.to_string(), view);
    }

    pub(super) fn unregister_view(&self, session_id: &str) {
        self.0.borrow_mut().views.remove(session_id);
    }

    /// Route `channel` to `view`; returns bytes that arrived early.
    pub(super) fn bind_channel(
        &self,
        channel: u32,
        view: WeakEntity<TerminalView>,
    ) -> Vec<PtyChunk> {
        let mut inner = self.0.borrow_mut();
        inner.channels.insert(channel, view);
        inner.pending.take(channel)
    }

    pub(super) fn retire_channel(&self, channel: u32) {
        let mut inner = self.0.borrow_mut();
        inner.channels.remove(&channel);
        inner.pending.retire(channel);
    }

    pub(super) fn last_grid(&self) -> Option<(u16, u16)> {
        self.0.borrow().last_grid
    }

    pub(super) fn set_last_grid(&self, grid: (u16, u16)) {
        self.0.borrow_mut().last_grid = Some(grid);
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn chunk(offset: u64, n: usize) -> PtyChunk {
        PtyChunk {
            offset,
            bytes: Bytes::from(vec![b'x'; n]),
        }
    }

    #[test]
    fn holds_until_bound() {
        let mut p = Pending::default();
        p.hold(3, vec![chunk(0, 4)]);
        p.hold(3, vec![chunk(4, 2)]);
        assert_eq!(p.held_bytes(3), 6);
        let got = p.take(3);
        assert_eq!(got.iter().map(|c| c.offset).collect::<Vec<_>>(), [0, 4]);
        assert!(p.take(3).is_empty());
    }

    #[test]
    fn retired_channels_drop_stragglers() {
        let mut p = Pending::default();
        p.hold(1, vec![chunk(0, 4)]);
        p.retire(1);
        assert_eq!(p.held_bytes(1), 0);
        p.hold(1, vec![chunk(4, 4)]);
        assert!(p.take(1).is_empty());
        // A new connection reuses channel numbers.
        p.retire(2);
        p.clear();
        p.hold(2, vec![chunk(0, 1)]);
        assert_eq!(p.take(2).len(), 1);
    }

    #[test]
    fn bounded_by_dropping_oldest() {
        let mut p = Pending::default();
        let big = PENDING_LIMIT / 2 + 1;
        p.hold(9, vec![chunk(0, big)]);
        p.hold(9, vec![chunk(big as u64, big)]);
        assert_eq!(p.held_bytes(9), big);
        assert_eq!(p.take(9)[0].offset, big as u64);
    }
}
