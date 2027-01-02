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
use vibe_jarvis::jobs::{CHEW, FABLE_ASK};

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

/// The brain escalating on its own: the user's words ("dig into that")
/// don't name a tier.
fn escalate_unasked(j: &Jarvis, request: &str, tier: &str) -> String {
    scripted(j, "dig into that", &escalate(request, tier))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fable_is_offered_and_only_starts_after_a_yes() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, _ui) = started(tmp.path()).await;
    let request = "audit the whole codebase";

    // Jarvis's own idea: offered, not run; a different question lets the
    // offer lapse, and a "yes" after that starts nothing.
    let a = ask_ok(&jarvis, &escalate_unasked(&jarvis, request, "fable")).await;
    assert!(a.contains(FABLE_ASK), "{a}");
    let j = job(&jarvis, "j1");
    assert_eq!((j.state, j.awaiting_yes), (JobState::Offered, true));
    assert_eq!(j.model, "claude-fable-5-1");
    assert_eq!(jarvis.jobs.pending().as_deref(), Some("j1"));
    let a = ask_ok(&jarvis, "what's running?").await;
    assert_eq!(a, "You asked: what's running?");
    assert_eq!(job(&jarvis, "j1").state, JobState::Declined);
    let a = ask_ok(&jarvis, "yes").await;
    assert_eq!(a, "You asked: yes");

    // A no drops it.
    ask_ok(&jarvis, &escalate_unasked(&jarvis, request, "fable")).await;
    let a = ask_ok(&jarvis, "nah").await;
    assert_eq!(a, "Alright, boss, I'll leave it.");
    assert_eq!(job(&jarvis, "j2").state, JobState::Declined);
    assert!(jarvis.jobs.pending().is_none());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(jobs_run(tmp.path()).is_empty(), "Fable ran without a yes");

    // A yes starts it, on Fable.
    ask_ok(&jarvis, &escalate_unasked(&jarvis, request, "fable")).await;
    let a = ask_ok(&jarvis, "Yeah, go for it.").await;
    assert_eq!(a, "Fable it is, boss. I'll tell you when it's done.");
    wait_for("the Fable job done", || {
        jarvis
            .jobs
            .get("j3")
            .is_some_and(|j| j.state == JobState::Done)
    })
    .await;
    wait_for("the gist", || {
        said_with(
            &jarvis,
            "Here's the gist, boss: Gist: audit the whole codebase",
        ) == 1
    })
    .await;
    let run = jobs_run(tmp.path());
    assert_eq!(run.len(), 1);
    assert_eq!(run[0].0, "claude-fable-5-1");
    assert!(brain_models(tmp.path()).iter().all(|m| m == "sonnet"));

    // The user asks for Fable by name: it starts, no "want it?".
    let a = ask_ok(
        &jarvis,
        &scripted(
            &jarvis,
            "have Fable look over the whole codebase",
            &escalate("look over the whole codebase", "fable"),
        ),
    )
    .await;
    assert!(a.contains(vibe_jarvis::jobs::FABLE_ON), "{a}");
    assert!(!a.contains(FABLE_ASK), "{a}");
    assert!(jarvis.jobs.pending().is_none());
    wait_for("the asked-for Fable job done", || {
        jarvis
            .jobs
            .get("j4")
            .is_some_and(|j| j.state == JobState::Done)
    })
    .await;
    let log = action_log(&jarvis);
    assert!(
        log.iter().any(|t| t.starts_with(
            "escalate (fable): authorized by: 'have Fable look over the whole codebase"
        ) && t.ends_with("(rule: \"Fable\" in the user's words)")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|t| t.starts_with("escalate (fable): asked: ") && t.ends_with("(offered)")),
        "{log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn override_phrases_pick_the_tier() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, _ui) = started(tmp.path()).await;

    // "Think hard on this": Opus at once, the brain isn't asked.
    let a = ask_ok(&jarvis, "Think hard on this: why is the parser stuck?").await;
    assert_eq!(a, CHEW);
    let j = job(&jarvis, "j1");
    assert_eq!(
        (j.tier.as_str(), j.request.as_str()),
        ("Opus", "why is the parser stuck?")
    );
    assert!(j.reason.contains("think hard on this"), "{}", j.reason);
    wait_for("the gist", || {
        said_with(
            &jarvis,
            "Here's the gist, boss: Gist: why is the parser stuck?",
        ) == 1
    })
    .await;

    // Just the phrase: the question before.
    assert_eq!(
        ask_ok(&jarvis, "how do the two plans compare").await,
        "You asked: how do the two plans compare"
    );
    assert_eq!(ask_ok(&jarvis, "think hard on it").await, CHEW);
    assert_eq!(job(&jarvis, "j2").request, "how do the two plans compare");

    // "Bring out Fable": the user asked for it, so it starts, no "want
    // it?".
    let a = ask_ok(&jarvis, "Bring out Fable: audit every session").await;
    assert_eq!(a, vibe_jarvis::jobs::FABLE_ON);
    let j = job(&jarvis, "j3");
    assert_eq!(j.tier, "Fable");
    assert_ne!(j.state, JobState::Offered);
    assert_eq!(j.request, "audit every session");
    assert!(jarvis.jobs.pending().is_none());
    assert!(
        action_log(&jarvis).iter().any(|t| t
            == "escalate (fable): authorized by: 'Bring out Fable: audit every session' (rule: \
                the user's own \"bring out fable\")"),
        "{:?}",
        action_log(&jarvis)
    );
    wait_for("the Fable job done", || {
        jarvis
            .jobs
            .get("j3")
            .is_some_and(|j| j.state == JobState::Done)
    })
    .await;
    // (The Opus jobs may still be starting: their order isn't fixed.)
    wait_for("three jobs run", || jobs_run(tmp.path()).len() == 3).await;
    let models: Vec<String> = jobs_run(tmp.path()).into_iter().map(|r| r.0).collect();
    assert_eq!(
        models.iter().filter(|m| *m == "claude-fable-5-1").count(),
        1,
        "{models:?}"
    );
    // A question or a "don't" with the phrase: only offered, nothing runs.
    for (line, id) in [
        ("should we use fable on the whole codebase audit?", "j4"),
        ("don't use fable on the whole codebase audit", "j5"),
    ] {
        let a = ask_ok(&jarvis, line).await;
        assert_eq!(a, FABLE_ASK, "{line}");
        assert_eq!(job(&jarvis, id).state, JobState::Offered, "{line}");
        assert_eq!(
            ask_ok(&jarvis, "nah").await,
            "Alright, boss, I'll leave it."
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(jobs_run(tmp.path()).len(), 3, "a Fable job ran unasked");
    assert!(
        action_log(&jarvis)
            .iter()
            .any(|t| t.starts_with("escalate (fable): asked: 'don't use fable")),
        "{:?}",
        action_log(&jarvis)
    );
    // No request at all: asks what.
    let tmp2 = tempfile::tempdir().unwrap();
    let (fresh, _ui) = started(tmp2.path()).await;
    assert_eq!(
        ask_ok(&fresh, "bring out the fable").await,
        "Fable on what, boss? Say the question with it."
    );
    assert!(fresh.jobs.list().is_empty());
    assert!(brain_models(tmp.path()).iter().all(|m| m == "sonnet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_fable_job_asks_again_before_each_retry() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, ui) = started(tmp.path()).await;

    ask_ok(
        &jarvis,
        &escalate_unasked(&jarvis, "fail always: migrate the whole project", "fable"),
    )
    .await;
    ask_ok(&jarvis, "yes").await;
    let failed = |attempts: u32| {
        jarvis.jobs.get("j1").is_some_and(|j| {
            j.state == JobState::Failed && j.attempts == attempts && j.awaiting_yes
        })
    };
    wait_for("the first failure", || failed(1)).await;
    wait_for("the retry question", || {
        said_with(&jarvis, "Want me to try again?") == 1
    })
    .await;
    assert_eq!(
        ui.toasts_with(
            "The Fable job on \"fail always: migrate the whole project\" fell over, boss"
        ),
        1
    );
    // Nothing retries by itself.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(jobs_run(tmp.path()).len(), 1);

    // A yes retries it; it fails again and asks again.
    let a = ask_ok(&jarvis, "yep").await;
    assert_eq!(a, "Trying Fable again, boss.");
    wait_for("the second failure", || failed(2)).await;
    wait_for("the second retry question", || {
        said_with(&jarvis, "Want me to try again?") == 2
    })
    .await;
    assert_eq!(jobs_run(tmp.path()).len(), 2);
    // Moving on lets it lapse: a later yes retries nothing.
    ask_ok(&jarvis, "what's running?").await;
    assert!(!job(&jarvis, "j1").awaiting_yes);
    assert_eq!(ask_ok(&jarvis, "yes").await, "You asked: yes");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(jobs_run(tmp.path()).len(), 2);
    assert!(
        jobs_run(tmp.path())
            .iter()
            .all(|r| r.0 == "claude-fable-5-1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_job_is_reported_with_why_and_retried_on_a_yes() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, ui) = started(tmp.path()).await;

    // A job that crashes: why (exit and stderr), and the question.
    assert!(
        ask_ok(&jarvis, &escalate("crash while digging", "opus"))
            .await
            .contains(CHEW)
    );
    wait_for("the crash reported", || {
        said_with(&jarvis, "Want me to try again?") == 1
    })
    .await;
    let j = job(&jarvis, "j1");
    assert_eq!(j.state, JobState::Failed);
    assert!(
        j.error.contains("exit status: 4") && j.error.contains("boom"),
        "{}",
        j.error
    );
    let said = jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .rev()
        .find(|c| c.text.contains("fell over"))
        .unwrap()
        .text;
    assert!(
        said.starts_with("The Opus job on \"crash while digging\" fell over, boss: claude exited"),
        "{said}"
    );
    assert!(said.contains("boom. Want me to try again?"), "{said}");
    assert_eq!(ui.toasts_with("fell over"), 1);
    // No: left alone.
    assert_eq!(
        ask_ok(&jarvis, "no thanks").await,
        "Alright, boss, I'll leave it."
    );
    assert!(!job(&jarvis, "j1").awaiting_yes);

    // One that fails once: a yes retries it and the gist comes back.
    ask_ok(
        &jarvis,
        &escalate("fail once then explain the build", "opus"),
    )
    .await;
    wait_for("the failure reported", || {
        said_with(&jarvis, "Want me to try again?") == 2
    })
    .await;
    assert!(job(&jarvis, "j2").error.contains("Overloaded"));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(jobs_run(tmp.path()).len(), 2, "retried without a yes");
    // "Try again" answers "want me to try again?" too.
    assert_eq!(
        ask_ok(&jarvis, "try again").await,
        format!("Trying again. {CHEW}")
    );
    wait_for("the retry done", || {
        jarvis
            .jobs
            .get("j2")
            .is_some_and(|j| j.state == JobState::Done && j.attempts == 2)
    })
    .await;
    wait_for("the gist", || {
        said_with(
            &jarvis,
            "Here's the gist, boss: Gist: fail once then explain",
        ) == 1
    })
    .await;
    assert!(job(&jarvis, "j2").error.is_empty());
}
