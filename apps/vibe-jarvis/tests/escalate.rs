//! Escalation, end to end against the fake claude
//! (`tests/fake-claude-jarvis.py`): the brain calls `escalate` through the
//! real `vibe-jarvis mcp`, the app runs the job as a one-off `claude` on
//! the bigger model, and its result comes back to the brain for the gist.
//! Unix only (the pipe in a temp dir is a unix socket).
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use serde_json::Value;
use vibe_client::jarvis::{JobState, JobView, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::jobs::CHEW;

async fn started(tmp: &Path) -> (Arc<Jarvis>, Arc<RecordingUi>) {
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(app_config(tmp, vec![]), ui.clone())
        .await
        .unwrap();
    (jarvis, ui)
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

/// The jobs the fake ran: `(model, request, argv)`.
fn jobs_run(tmp: &Path) -> Vec<(String, String, Vec<String>)> {
    std::fs::read_to_string(tmp.join("fake-state/jobs"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (
                v["model"].as_str().unwrap().to_string(),
                v["request"].as_str().unwrap().to_string(),
                v["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|a| a.as_str().unwrap().to_string())
                    .collect(),
            )
        })
        .collect()
}

/// Every brain start ran on Sonnet.
fn brain_models(tmp: &Path) -> Vec<String> {
    std::fs::read_to_string(tmp.join("fake-state/starts"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let argv: Vec<String> = serde_json::from_str(l).unwrap();
            let i = argv.iter().position(|a| a == "--model").unwrap();
            argv[i + 1].clone()
        })
        .collect()
}

fn job(j: &Jarvis, id: &str) -> JobView {
    j.jobs.get(id).unwrap_or_else(|| panic!("no job {id}"))
}

fn said_with(j: &Jarvis, needle: &str) -> usize {
    j.hub
        .panel()
        .conversation
        .iter()
        .filter(|c| c.who != Who::User && c.text.contains(needle))
        .count()
}

fn escalate(request: &str, tier: &str) -> String {
    format!(
        "tool escalate {}",
        serde_json::json!({"request": request, "tier": tier, "reason": "root cause"})
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hard_request_becomes_an_opus_job_and_its_gist_is_read_back() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, _ui) = started(tmp.path()).await;

    let a = ask_ok(
        &jarvis,
        &escalate("why does CI keep failing? use list_hosts", "opus"),
    )
    .await;
    assert!(a.contains(CHEW), "{a}");
    wait_for("the job done", || {
        jarvis
            .jobs
            .get("j1")
            .is_some_and(|j| j.state == JobState::Done)
    })
    .await;
    let j = job(&jarvis, "j1");
    assert_eq!(j.model, "claude-opus-5-5");
    assert_eq!(j.tier, "Opus");
    assert_eq!(j.attempts, 1);
    assert!(j.started_ms > 0 && j.finished_ms >= j.started_ms);
    // The whole result is kept, and the job used the read-only tools.
    assert!(
        j.result.contains("The long version, from claude-opus-5-5"),
        "{}",
        j.result
    );
    assert!(j.result.contains("Hosts: No hosts known"), "{}", j.result);
    // The brain got the result and gave the gist.
    wait_for("the gist", || {
        said_with(&jarvis, "Here's the gist, boss: Gist:") == 1
    })
    .await;
    // The panel lists it.
    assert_eq!(jarvis.hub.status().jobs.len(), 1);

    // One job, on Opus, with the jobs' MCP server (no escalate).
    let run = jobs_run(tmp.path());
    assert_eq!(run.len(), 1);
    assert_eq!(run[0].0, "claude-opus-5-5");
    assert_eq!(run[0].1, "why does CI keep failing? use list_hosts");
    let allowed = run[0]
        .2
        .iter()
        .find(|a| a.starts_with("--allowedTools="))
        .unwrap();
    assert!(!allowed.contains("escalate"), "{allowed}");
    let mcp = std::fs::read_to_string(tmp.path().join("work/jobs/mcp.json")).unwrap();
    assert!(mcp.contains("--jobs"), "{mcp}");
    // The brain stayed on Sonnet throughout.
    let models = brain_models(tmp.path());
    assert!(!models.is_empty());
    assert!(models.iter().all(|m| m == "sonnet"), "{models:?}");
}
