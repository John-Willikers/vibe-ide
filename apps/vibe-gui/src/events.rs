//! Batching of daemon events on their way into the UI.
//!
//! The event loop in [`crate::app`] waits for one event, then drains what
//! else is already queued (up to [`MAX_BATCH`] events or [`BATCH_BUDGET`]),
//! groups it with [`group`] and applies the whole [`EventBatch`] in one
//! entity update, so a burst of PTY output costs one UI update, and each
//! terminal (Task 2.4) is notified at most once per batch.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use vibe_proto::ServerMsg;
use vibe_transport::ClientEvent;

/// Most events applied in one UI update.
pub const MAX_BATCH: usize = 256;
/// Longest time spent collecting one batch.
pub const BATCH_BUDGET: Duration = Duration::from_millis(4);
/// Queue depth (after taking a batch) worth a debug log line.
pub const QUEUE_DEPTH_LOG: usize = 1024;

/// PTY output for one channel, in arrival order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyChunk {
    /// Session-stream offset of `bytes[0]`.
    pub offset: u64,
    pub bytes: Bytes,
}

/// One batch of events, grouped for dispatch.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EventBatch {
    /// PTY output per channel; each channel's chunks keep their order.
    pub pty: BTreeMap<u32, Vec<PtyChunk>>,
    /// Unsolicited daemon messages, in order.
    pub server: Vec<ServerMsg>,
    /// The connection closed (always the last event of a stream).
    pub disconnected: bool,
}

impl EventBatch {
    /// The daemon pushes the Schedules panel follows, in order: saved or
    /// deleted schedules, and runs starting and finishing (protocol 43).
    /// They go to the panel whatever screen is showing, so a finished run
    /// still toasts from a workspace.
    pub fn schedule_msgs(&self) -> impl Iterator<Item = &ServerMsg> {
        self.server.iter().filter(|m| is_schedule_msg(m))
    }
}

/// True for a daemon push about schedules ([`EventBatch::schedule_msgs`]).
pub fn is_schedule_msg(m: &ServerMsg) -> bool {
    matches!(
        m,
        ServerMsg::Schedules(_)
            | ServerMsg::ScheduleRunStarted(_)
            | ServerMsg::ScheduleRunFinished(_)
    )
}

/// Group `events` (in arrival order) into an [`EventBatch`].
pub fn group(events: impl IntoIterator<Item = ClientEvent>) -> EventBatch {
    let mut batch = EventBatch::default();
    for ev in events {
        match ev {
            ClientEvent::Pty {
                channel,
                offset,
                bytes,
            } => batch
                .pty
                .entry(channel)
                .or_default()
                .push(PtyChunk { offset, bytes }),
            ClientEvent::Server(msg) => batch.server.push(msg),
            ClientEvent::Disconnected => batch.disconnected = true,
        }
    }
    batch
}

#[cfg(test)]
mod tests {
    use vibe_proto::ServerMsg;

    use super::*;

    fn pty(channel: u32, offset: u64, b: &'static [u8]) -> ClientEvent {
        ClientEvent::Pty {
            channel,
            offset,
            bytes: Bytes::from_static(b),
        }
    }

    #[test]
    fn groups_pty_by_channel_in_order() {
        let b = group([
            pty(2, 0, b"a"),
            pty(1, 10, b"x"),
            ClientEvent::Server(ServerMsg::Pong),
            pty(2, 1, b"b"),
            pty(1, 11, b"y"),
            ClientEvent::Server(ServerMsg::Ok),
        ]);
        assert_eq!(b.pty.len(), 2);
        let offsets = |ch: u32| b.pty[&ch].iter().map(|c| c.offset).collect::<Vec<_>>();
        assert_eq!(offsets(1), [10, 11]);
        assert_eq!(offsets(2), [0, 1]);
        assert_eq!(b.pty[&2][1].bytes, Bytes::from_static(b"b"));
        assert_eq!(b.server, [ServerMsg::Pong, ServerMsg::Ok]);
        assert!(!b.disconnected);
    }

    #[test]
    fn disconnect_is_flagged() {
        let b = group([pty(1, 0, b"z"), ClientEvent::Disconnected]);
        assert!(b.disconnected);
        assert_eq!(b.pty[&1].len(), 1);
        assert!(group([]).pty.is_empty());
    }

    #[test]
    fn schedule_pushes_are_picked_out_in_order() {
        use vibe_proto::{ScheduleRun, ScheduleRunStatus, ScheduleTrigger};
        let run = |status| {
            Box::new(ScheduleRun {
                id: "1".into(),
                schedule_id: "s".into(),
                trigger: ScheduleTrigger::Manual,
                started: 0,
                finished: None,
                status,
                output: String::new(),
                exit_code: None,
                session_id: None,
                issues: Vec::new(),
                format: vibe_proto::OutputFormat::Text,
            })
        };
        let b = group([
            ClientEvent::Server(ServerMsg::ScheduleRunStarted(run(
                ScheduleRunStatus::Running,
            ))),
            ClientEvent::Server(ServerMsg::Pong),
            ClientEvent::Server(ServerMsg::Schedules(Vec::new())),
            ClientEvent::Server(ServerMsg::ScheduleRunFinished(run(
                ScheduleRunStatus::Succeeded,
            ))),
        ]);
        let picked: Vec<_> = b.schedule_msgs().collect();
        assert_eq!(picked.len(), 3);
        assert!(matches!(picked[0], ServerMsg::ScheduleRunStarted(_)));
        assert!(matches!(picked[1], ServerMsg::Schedules(_)));
        assert!(matches!(picked[2], ServerMsg::ScheduleRunFinished(_)));
        assert!(!is_schedule_msg(&ServerMsg::Pong));
    }
}
