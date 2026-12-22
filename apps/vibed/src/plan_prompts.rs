//! The issue planner's agent setup: Claude's arguments (tools, the
//! planner tool server, the system prompt) for Plan threads and spikes,
//! and the first prompts of spikes and of sessions started from issues.
//!
//! STUB: signatures are the contract; bodies are being filled in.

use std::path::Path;

use vibe_proto::{IssueDraft, Spike};

/// Name of the planner tool server in `--mcp-config` (tools show up to
/// Claude, and in hooks, as `mcp__vibe-plan__<tool>`).
pub(crate) const MCP_SERVER: &str = "vibe-plan";

/// Every extra argument a Plan thread's Claude gets (persisted as the
/// session's `extra_args`): read/search-only built-in tools, the planner
/// tool server (`<vibed_exe> plan-mcp --thread-dir <thread_dir>`), and the
/// planner system prompt.
pub(crate) fn planner_args(vibed_exe: &Path, thread_dir: &Path, project_name: &str) -> Vec<String> {
    let _ = (vibed_exe, thread_dir, project_name);
    Vec::new()
}

/// Every extra argument a spike's Claude gets: full tools in its
/// worktree, `git push` refused, the spike tool server (`plan-mcp
/// --thread-dir <thread_dir> --spike <spike.id>`), and the spike system
/// prompt.
pub(crate) fn spike_args(vibed_exe: &Path, thread_dir: &Path, spike: &Spike) -> Vec<String> {
    let _ = (vibed_exe, thread_dir, spike);
    Vec::new()
}

/// The first message a spike's session is sent.
pub(crate) fn spike_first_prompt(spike: &Spike, draft: Option<&IssueDraft>) -> String {
    let _ = draft;
    spike.goal.clone()
}
