//! Usage meter: what the agents' own transcripts say they used, priced at
//! API rates.
//!
//! - [`pricing`]: the built-in $/MTok table plus `[usage.prices]`
//!   overrides, and the µ$ cost of a set of [`vibe_proto::TokenCounts`].
//! - [`claude`]: one Claude Code transcript line (`~/.claude/projects/**/*.jsonl`)
//!   to a billable record.
//! - [`store`]: the incremental scan of those transcripts into hourly
//!   buckets, kept in `<state>/usage/claude.json`, and the
//!   [`vibe_proto::UsageHistory`] query over them.
//!
//! Only Claude is read so far; another agent gets its own line parser next
//! to `claude` and its own store file.

pub(crate) mod claude;
pub(crate) mod pricing;
pub(crate) mod store;
