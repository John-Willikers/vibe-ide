//! `vibed plan-mcp`: the planner tool server, an MCP server on stdio that
//! Claude starts for a Plan thread (and a spike). Its tools edit the
//! thread's drafts and spikes in the plan store directly (under the
//! store's lock); the daemon sees each tool call through its PostToolUse
//! hook and pushes the new state to clients.
//!
//! STUB: being filled in.

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    std::process::exit(2);
}
