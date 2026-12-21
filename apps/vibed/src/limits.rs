//! Plan limits: what each agent account last reported about its usage
//! windows, kept for the clients this daemon serves.
//!
//! Claude reports a `rate_limit_event` after requests in a chat turn
//! ([`vibe_agent::RateLimit`], announced as `ChatNotice::RateLimit`). The
//! daemon merges each report into that agent's [`AccountLimits`]
//! ([`Limits::apply`]):
//!
//! 1. Each reported window replaces the stored one of the same kind;
//!    windows the report doesn't mention are kept (a report without any
//!    windows only updates the status). Every reported window gets a
//!    `(now, used_bp)` sample; samples older than [`SAMPLE_SPAN`] are
//!    dropped and at most [`MAX_SAMPLES`] stay (the clients' pace
//!    estimate). A window that reset (its `resets_at` moved later by more
//!    than [`RESET_SLACK`]) starts its samples afresh.
//! 2. When `using_overage` turns on or off, a line is appended to the
//!    overage ledger, `<state>/usage/overage.jsonl`
//!    (`{"at":<unix secs>,"agent":"claude","overage":true}`), which
//!    [`overage_spans`] reads back as spans of extra usage. The ledger, not
//!    `overage_since`, is the source of truth for those spans; duplicate
//!    on or off lines (e.g. after `limits.json` was lost) are tolerated.
//! 3. The result is saved to `<state>/usage/limits.json` (a cache: written
//!    to a temp file, then renamed, not synced) and published on a watch channel
//!    ([`Limits::subscribe`]) that each connection relays to its client as
//!    `ServerMsg::UsageLimits`.
//!
//! Reports reach the store through a broadcast channel that may drop some
//! under load, so it keeps only the latest values and never relies on
//! seeing every report. A missing or unreadable `limits.json` starts empty.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vibe_agent::RateLimit;
use vibe_proto::{AccountLimits, LimitWindow, UsageLimits};

/// Samples older than this (seconds) are dropped.
pub(crate) const SAMPLE_SPAN: u64 = 3 * 3600;
/// Samples kept per window at most (the newest).
pub(crate) const MAX_SAMPLES: usize = 120;
/// A window whose `resets_at` moves later by more than this (seconds) has
/// reset: its old samples would bend the pace estimate.
pub(crate) const RESET_SLACK: u64 = 60;
/// The saved limits, under `<state>/usage`.
const LIMITS_FILE: &str = "limits.json";
/// The overage ledger, under `<state>/usage`.
const LEDGER_FILE: &str = "overage.jsonl";

/// `limits.json`: room for daemon-only state next to the wire type.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    limits: UsageLimits,
}

/// See the module docs. Shared behind an `Arc`.
pub(crate) struct Limits {
    /// `<state>/usage`.
    dir: PathBuf,
    tx: watch::Sender<UsageLimits>,
    /// Serializes [`Limits::apply`]: merge, ledger and save in order.
    applying: Mutex<()>,
}

impl Limits {
    /// The limits saved under `state_dir` (blocking, briefly); empty if
    /// there are none or they can't be read.
    pub fn open(state_dir: &Path) -> Self {
        let dir = state_dir.join("usage");
        let saved = std::fs::read(dir.join(LIMITS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
            .unwrap_or_default()
            .limits;
        let (tx, _) = watch::channel(saved);
        Self {
            dir,
            tx,
            applying: Mutex::new(()),
        }
    }

    /// Merge `agent`'s report, made at `now` (unix seconds), save and
    /// publish it (blocking: writes files).
    pub fn apply(&self, agent: &str, limit: &RateLimit, now: u64) {
        let _guard = self.applying.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = self.current();
        let i = match next.accounts.iter().position(|a| a.agent == agent) {
            Some(i) => i,
            None => {
                next.accounts.push(AccountLimits {
                    agent: agent.to_string(),
                    windows: Vec::new(),
                    status: String::new(),
                    overage_status: None,
                    overage_disabled_reason: None,
                    using_overage: false,
                    overage_since: None,
                    seen_at: now,
                });
                next.accounts.len() - 1
            }
        };
        let account = &mut next.accounts[i];
        merge(account, limit, now);
        let flipped = account.using_overage != limit.using_overage;
        if flipped {
            account.overage_since = limit.using_overage.then_some(now);
            self.log_overage(agent, limit.using_overage, now);
        }
        account.using_overage = limit.using_overage;
        next.accounts.sort_by(|a, b| a.agent.cmp(&b.agent));
        if let Err(e) = self.save(&next) {
            eprintln!(
                "vibed: saving {}: {e}",
                self.dir.join(LIMITS_FILE).display()
            );
        }
        self.tx.send_replace(next);
    }

    /// Every change from now on (the current value counts as seen).
    pub fn subscribe(&self) -> watch::Receiver<UsageLimits> {
        self.tx.subscribe()
    }

    /// The limits as last published.
    pub fn current(&self) -> UsageLimits {
        self.tx.borrow().clone()
    }

    /// Write `limits` to a temp file in the directory and rename it over
    /// `limits.json`. Not synced: the file is a cache, and the rename
    /// already keeps it whole.
    fn save(&self, limits: &UsageLimits) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        let saved = Saved {
            limits: limits.clone(),
        };
        serde_json::to_writer(&mut tmp, &saved)?;
        tmp.persist(self.dir.join(LIMITS_FILE))
            .map_err(|e| e.error)?;
        Ok(())
    }

    /// Append an overage on/off line to the ledger.
    fn log_overage(&self, agent: &str, overage: bool, now: u64) {
        let path = self.dir.join(LEDGER_FILE);
        let line = serde_json::json!({"at": now, "agent": agent, "overage": overage});
        let res = std::fs::create_dir_all(&self.dir).and_then(|()| {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            f.write_all(format!("{line}\n").as_bytes())
        });
        if let Err(e) = res {
            eprintln!("vibed: writing {}: {e}", path.display());
        }
    }
}

/// Fold a report into the account (all but the overage on/off state).
fn merge(account: &mut AccountLimits, limit: &RateLimit, now: u64) {
    for w in &limit.windows {
        let mut samples = match account.windows.iter().position(|o| o.kind == w.kind) {
            Some(j) => {
                let old = account.windows.remove(j);
                match (old.resets_at, w.resets_at) {
                    (Some(was), Some(now_at)) if now_at > was.saturating_add(RESET_SLACK) => {
                        Vec::new()
                    }
                    _ => old.samples,
                }
            }
            None => Vec::new(),
        };
        samples.push((now, w.used_bp));
        samples.retain(|(t, _)| now.saturating_sub(*t) <= SAMPLE_SPAN);
        if samples.len() > MAX_SAMPLES {
            samples.drain(..samples.len() - MAX_SAMPLES);
        }
        account.windows.push(LimitWindow {
            kind: w.kind.clone(),
            used_bp: w.used_bp,
            resets_at: w.resets_at,
            samples,
        });
    }
    account.windows.sort_by(|a, b| a.kind.cmp(&b.kind));
    account.status = limit.status.clone();
    account.overage_status = limit.overage_status.clone();
    account.overage_disabled_reason = limit.overage_disabled_reason.clone();
    account.seen_at = now;
}

/// `agent`'s spans of extra usage from the ledger under `state_dir`, as
/// `[start, end)` unix seconds, oldest first; the one still running has no
/// end. Unreadable lines are skipped.
// Only the tests read the ledger so far; the usage history will.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn overage_spans(state_dir: &Path, agent: &str) -> Vec<(u64, Option<u64>)> {
    let text =
        std::fs::read_to_string(state_dir.join("usage").join(LEDGER_FILE)).unwrap_or_default();
    let mut spans: Vec<(u64, Option<u64>)> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(at), Some(on)) = (
            v.get("at").and_then(serde_json::Value::as_u64),
            v.get("overage").and_then(serde_json::Value::as_bool),
        ) else {
            continue;
        };
        if v.get("agent").and_then(serde_json::Value::as_str) != Some(agent) {
            continue;
        }
        let open = spans.last().is_some_and(|(_, end)| end.is_none());
        match (on, open) {
            (true, false) => spans.push((at, None)),
            (false, true) => {
                if let Some(last) = spans.last_mut() {
                    last.1 = Some(at);
                }
            }
            // Already on, or already off.
            _ => {}
        }
    }
    spans
}

/// Unix seconds now.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_agent::RateWindow;

    fn report(using_overage: bool, windows: &[(&str, u32)]) -> RateLimit {
        RateLimit {
            status: "allowed".into(),
            overage_status: Some("allowed".into()),
            overage_disabled_reason: None,
            using_overage,
            windows: windows
                .iter()
                .map(|(kind, used_bp)| RateWindow {
                    kind: (*kind).into(),
                    used_bp: *used_bp,
                    resets_at: Some(1_000_000),
                })
                .collect(),
        }
    }

    fn kinds(l: &Limits) -> Vec<String> {
        l.current().accounts[0]
            .windows
            .iter()
            .map(|w| w.kind.clone())
            .collect()
    }

    #[test]
    fn apply_merges_windows_and_keeps_unreported() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        l.apply("claude", &report(false, &[("seven_day", 1900)]), 10);
        l.apply("claude", &report(false, &[("five_hour", 6250)]), 20);
        let cur = l.current();
        assert_eq!(cur.accounts.len(), 1);
        let a = &cur.accounts[0];
        assert_eq!(a.agent, "claude");
        assert_eq!(a.seen_at, 20);
        assert_eq!(kinds(&l), ["five_hour", "seven_day"]);
        assert_eq!(a.windows[0].used_bp, 6250);
        assert_eq!(a.windows[0].samples, [(20, 6250)]);
        assert_eq!(a.windows[1].used_bp, 1900);
        assert_eq!(a.windows[1].samples, [(10, 1900)]);

        // The same kind again replaces it and adds a sample.
        l.apply("claude", &report(false, &[("seven_day", 2000)]), 30);
        let w = &l.current().accounts[0].windows[1];
        assert_eq!(w.used_bp, 2000);
        assert_eq!(w.samples, [(10, 1900), (30, 2000)]);
    }

    #[test]
    fn a_report_without_windows_keeps_them() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        l.apply("claude", &report(false, &[("seven_day", 1900)]), 10);
        let mut bare = report(false, &[]);
        bare.status = "allowed_warning".into();
        l.apply("claude", &bare, 20);
        let a = &l.current().accounts[0];
        assert_eq!(a.status, "allowed_warning");
        assert_eq!(a.seen_at, 20);
        assert_eq!(a.windows.len(), 1);
        assert_eq!(a.windows[0].samples, [(10, 1900)]);
    }

    #[test]
    fn accounts_are_per_agent_and_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        l.apply("zeta", &report(false, &[("five_hour", 1)]), 1);
        l.apply("claude", &report(false, &[("five_hour", 2)]), 2);
        let agents: Vec<_> = l.current().accounts.into_iter().map(|a| a.agent).collect();
        assert_eq!(agents, ["claude", "zeta"]);
    }

    #[test]
    fn samples_drop_after_three_hours() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        l.apply("claude", &report(false, &[("five_hour", 100)]), 0);
        l.apply("claude", &report(false, &[("five_hour", 200)]), 4 * 3600);
        assert_eq!(
            l.current().accounts[0].windows[0].samples,
            [(4 * 3600, 200)]
        );
    }

    #[test]
    fn samples_restart_when_the_window_resets() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        let at = |resets_at, used_bp| RateLimit {
            windows: vec![RateWindow {
                kind: "five_hour".into(),
                used_bp,
                resets_at: Some(resets_at),
            }],
            ..report(false, &[])
        };
        l.apply("claude", &at(1000, 9000), 10);
        // Jitter within the slack is the same window.
        l.apply("claude", &at(1000 + RESET_SLACK, 9100), 20);
        assert_eq!(
            l.current().accounts[0].windows[0].samples,
            [(10, 9000), (20, 9100)]
        );
        l.apply("claude", &at(19000, 100), 30);
        assert_eq!(l.current().accounts[0].windows[0].samples, [(30, 100)]);
    }

    #[test]
    fn samples_are_capped() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        for t in 0..(MAX_SAMPLES as u64 + 10) {
            l.apply("claude", &report(false, &[("five_hour", t as u32)]), t);
        }
        let s = &l.current().accounts[0].windows[0].samples;
        assert_eq!(s.len(), MAX_SAMPLES);
        assert_eq!(s[0].0, 10);
        assert_eq!(s.last().unwrap().0, MAX_SAMPLES as u64 + 9);
    }

    #[test]
    fn overage_flip_writes_ledger_and_since() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        let since = |l: &Limits| l.current().accounts[0].overage_since;
        l.apply("claude", &report(false, &[("five_hour", 9000)]), 50);
        assert_eq!(since(&l), None);
        l.apply("claude", &report(true, &[("five_hour", 10_000)]), 100);
        assert_eq!(since(&l), Some(100));
        assert!(l.current().accounts[0].using_overage);
        l.apply("claude", &report(true, &[("five_hour", 10_000)]), 200);
        assert_eq!(since(&l), Some(100));
        assert_eq!(overage_spans(tmp.path(), "claude"), [(100, None)]);
        l.apply("claude", &report(false, &[("five_hour", 0)]), 300);
        assert_eq!(since(&l), None);

        let ledger = std::fs::read_to_string(tmp.path().join("usage/overage.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = ledger
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                serde_json::json!({"at": 100, "agent": "claude", "overage": true}),
                serde_json::json!({"at": 300, "agent": "claude", "overage": false}),
            ]
        );
        assert_eq!(overage_spans(tmp.path(), "claude"), [(100, Some(300))]);
        assert_eq!(overage_spans(tmp.path(), "other"), []);
    }

    #[test]
    fn overage_spans_skip_bad_lines_and_other_agents() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(overage_spans(tmp.path(), "claude"), []);
        std::fs::create_dir_all(tmp.path().join("usage")).unwrap();
        std::fs::write(
            tmp.path().join("usage/overage.jsonl"),
            concat!(
                "{\"at\":1,\"agent\":\"claude\",\"overage\":true}\n",
                "garbage\n",
                "{\"at\":2,\"agent\":\"other\",\"overage\":false}\n",
                "{\"at\":3,\"agent\":\"claude\",\"overage\":true}\n",
                "{\"at\":5,\"agent\":\"claude\",\"overage\":false}\n",
                "{\"at\":6,\"agent\":\"claude\",\"overage\":false}\n",
                "{\"at\":8,\"agent\":\"claude\",\"overage\":true}\n",
            ),
        )
        .unwrap();
        assert_eq!(
            overage_spans(tmp.path(), "claude"),
            [(1, Some(5)), (8, None)]
        );
    }

    #[test]
    fn subscribers_see_each_report() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        let mut rx = l.subscribe();
        assert!(!rx.has_changed().unwrap());
        l.apply("claude", &report(false, &[("five_hour", 1)]), 1);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), l.current());
    }

    #[test]
    fn persists_and_reloads() {
        let tmp = tempfile::tempdir().unwrap();
        let l = Limits::open(tmp.path());
        l.apply("claude", &report(true, &[("seven_day", 1900)]), 10);
        let again = Limits::open(tmp.path());
        assert_eq!(again.current(), l.current());
        assert_eq!(again.current().accounts.len(), 1);
        // No temp file is left behind.
        let names: Vec<_> = std::fs::read_dir(tmp.path().join("usage"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!names.iter().any(|n| n.contains("tmp")), "{names:?}");
        // Saved wrapped, for daemon-only state next to it.
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("usage/limits.json")).unwrap())
                .unwrap();
        assert_eq!(raw["limits"]["accounts"][0]["agent"], "claude");
    }

    #[test]
    fn a_missing_or_corrupt_file_is_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(Limits::open(tmp.path()).current(), UsageLimits::default());
        std::fs::create_dir_all(tmp.path().join("usage")).unwrap();
        std::fs::write(tmp.path().join("usage/limits.json"), "{not json").unwrap();
        let l = Limits::open(tmp.path());
        assert_eq!(l.current(), UsageLimits::default());
        // Missing fields default.
        std::fs::write(tmp.path().join("usage/limits.json"), "{}").unwrap();
        assert_eq!(Limits::open(tmp.path()).current(), UsageLimits::default());
        // And it is replaced by the next report.
        l.apply("claude", &report(false, &[("five_hour", 1)]), 1);
        assert_eq!(Limits::open(tmp.path()).current(), l.current());
    }
}
