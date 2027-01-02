//! Spinning up work on issues (filled in by the dispatcher stage).

use std::sync::Arc;

use serde_json::Value;

use crate::gate::Tier;
use crate::hosts::HostPool;
use crate::tools::ToolSpec;

pub fn specs() -> Vec<ToolSpec> {
    Vec::new()
}

pub fn is_dispatch_action(_name: &str) -> bool {
    false
}

pub fn is_dispatch_tool(_name: &str) -> bool {
    false
}

pub fn classify(_name: &str, _args: &Value) -> (Tier, Option<String>) {
    (Tier::Everyday, None)
}

pub async fn prepare(
    _pool: &Arc<HostPool>,
    name: &str,
    _args: &Value,
) -> Result<(Value, String), String> {
    Err(format!("{name} isn't risky."))
}

pub async fn run(_pool: &Arc<HostPool>, name: &str, _args: &Value) -> Result<String, String> {
    Err(format!("unknown tool {name:?}"))
}
