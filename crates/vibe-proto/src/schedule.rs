//! Helpers for the schedule types (see [`crate::Schedule`]).

/// A run's timeout when [`crate::Schedule::timeout_secs`] is 0: 30 min.
pub const DEFAULT_TIMEOUT_SECS: u32 = 30 * 60;
