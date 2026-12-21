# 📊 Usage Meter Implementation Plan

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans (or superpowers:subagent-driven-development) to implement this plan task-by-task.
> Design: [2026-12-21-usage-meter.md](2026-12-21-usage-meter.md). Author: John-Willikers. Times are America/Chicago.

**Goal:** add a live plan-limit pill with overage tracking to the top bar, and a Settings → Usage panel with weekly and monthly history and API-equivalent cost.

**Architecture:**
- **Live limits:**
  - vibe-agent's stream-json parser stops dropping `rate_limit_event`. It reports the event in `LineInfo`.
  - vibe-core turns it into a `ChatNotice::RateLimit`.
  - vibed's new `limits` module merges each one into a per-account snapshot. It persists the snapshot, appends an overage ledger, and publishes it on a `watch` channel that every connection relays as `ServerMsg::UsageLimits`.
- **History:**
  - vibed's new `usage` module incrementally scans `~/.claude/projects/**/*.jsonl` into **hourly UTC buckets**.
  - Buckets are keyed by model, project and overage. Tokens are deduplicated by `message.id` + `requestId`.
  - It answers `ClientMsg::GetUsageHistory`, pricing each row from a built-in, config-overridable table.
  - The GUI rolls the hours up into its own local days. The user's PC is on Chicago time, which keeps the server free of a tz database.

**Tech stack:** Rust 2024, tokio (`watch`, `spawn_blocking`), serde/serde_json, chrono (already a workspace dep), GPUI + gpui-component in the GUI.

**Conventions:**
- Protocol changes are append-only. Bump `PROTOCOL_VERSION` 13 → 14.
- Tests go next to the code (`#[cfg(test)]`) except the proto codec tests (`crates/vibe-proto/tests/codec.rs`).
- Run `cargo fmt` and `cargo clippy --workspace --all-targets -- -D warnings` before each commit.
- Commits are Conventional, with the `Co-Authored-By` trailer.

**Known gap (documented, not fixed):** rate-limit events only come from the **chat view** (headless stream-json). Turns typed in the console PTY don't emit them. The history panel still counts console usage, because it reads the transcripts.

---

### Task 1 🧱: Protocol types and messages (M.4, first half)

**Files:**
- Modify: `crates/vibe-proto/src/messages.rs` (append to `ClientMsg`, `ServerMsg`; new structs at the end, before `ErrorCode`)
- Modify: `crates/vibe-proto/src/lib.rs:26` (`PROTOCOL_VERSION = 14`), re-export new types
- Test: `crates/vibe-proto/tests/codec.rs`

**Step 1: Write the failing test**, appended to the `ServerMsg` sample list near line 833 (follow the `UpdateInfo` examples):

```rust
v.push(ServerMsg::UsageLimits(UsageLimits {
    accounts: vec![AccountLimits {
        agent: "claude".into(),
        windows: vec![LimitWindow {
            kind: "seven_day".into(),
            used_bp: 1900,
            resets_at: Some(1_798_203_600),
            samples: vec![(1_798_000_000, 1800), (1_798_000_600, 1900)],
        }],
        status: "allowed".into(),
        overage_status: Some("rejected".into()),
        overage_disabled_reason: Some("out_of_credits".into()),
        using_overage: false,
        overage_since: None,
        seen_at: 1_798_000_600,
    }],
}));
v.push(ServerMsg::UsageHistory(Box::new(UsageHistory {
    rows: vec![UsageRow {
        hour: 1_798_000_000 / 3600,
        agent: "claude".into(),
        model: "claude-opus-5-5".into(),
        project: "vibe-ide".into(),
        overage: false,
        messages: 3,
        tokens: TokenCounts { input: 10, output: 1725, cache_read: 213_443, cache_write_5m: 0, cache_write_1h: 51_170 },
        cost_usd_micros: Some(486_589),
    }],
    skipped_lines: 2,
    unpriced_models: vec!["mystery-1".into()],
    scanned_at: 1_798_000_700,
})));
```

and to the `ClientMsg` list:

```rust
v.push(ClientMsg::GetUsageHistory { from_hour: 499_000, to_hour: 499_744 });
```

**Step 2:** Run `cargo test -p vibe-proto --test codec`. Expected: compile errors (unknown types).

**Step 3: Implement.** Append `GetUsageHistory` as the **last** `ClientMsg` variant, and `UsageLimits`, `UsageHistory` as the **last** `ServerMsg` variants:

```rust
    /// Token usage in `[from_hour, to_hour)` (hours since the Unix epoch,
    /// UTC), after the daemon reads what's new in the agents' logs.
    /// Replies [`ServerMsg::UsageHistory`].
    GetUsageHistory { from_hour: u64, to_hour: u64 },
```

```rust
    /// The latest plan limits per agent account. Pushed on connect and
    /// whenever a running agent reports new ones.
    UsageLimits(UsageLimits),
    /// Reply to [`ClientMsg::GetUsageHistory`] (boxed: it's large).
    UsageHistory(Box<UsageHistory>),
```

```rust
/// Plan limits, as agents last reported them ([`ServerMsg::UsageLimits`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimits {
    pub accounts: Vec<AccountLimits>,
}

/// One agent account's limits (for Claude: the logged-in plan).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLimits {
    /// Agent name, e.g. `claude`.
    pub agent: String,
    /// Each window the agent reported, e.g. `five_hour`, `seven_day`,
    /// `seven_day_opus`, sorted by kind.
    pub windows: Vec<LimitWindow>,
    /// `allowed`, `allowed_warning`, `rejected`...
    pub status: String,
    pub overage_status: Option<String>,
    pub overage_disabled_reason: Option<String>,
    /// Usage past the plan is being billed as extra usage right now.
    pub using_overage: bool,
    /// When `using_overage` last turned on (unix seconds).
    pub overage_since: Option<u64>,
    /// When the agent last reported (unix seconds).
    pub seen_at: u64,
}

/// One rate-limit window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWindow {
    pub kind: String,
    /// Utilization in basis points (1900 = 19%; may exceed 10000).
    pub used_bp: u32,
    pub resets_at: Option<u64>,
    /// Recent `(unix seconds, used_bp)` readings, oldest first, the last
    /// 3 hours at most: the pace estimate.
    pub samples: Vec<(u64, u32)>,
}

/// Reply to [`ClientMsg::GetUsageHistory`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageHistory {
    pub rows: Vec<UsageRow>,
    /// Log lines that couldn't be read (all time).
    pub skipped_lines: u64,
    /// Models seen in `rows` with no price.
    pub unpriced_models: Vec<String>,
    pub scanned_at: u64,
}

/// Usage of one (hour, agent, model, project, overage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    /// Hours since the Unix epoch (UTC).
    pub hour: u64,
    pub agent: String,
    pub model: String,
    /// Project folder name (the transcript's cwd basename).
    pub project: String,
    /// Used while the account was in overage.
    pub overage: bool,
    pub messages: u64,
    pub tokens: TokenCounts,
    /// API-equivalent cost; `None` if the model has no price.
    pub cost_usd_micros: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl TokenCounts {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write_5m + self.cache_write_1h
    }
    pub fn add(&mut self, o: &TokenCounts) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
    }
}
```

Bump `PROTOCOL_VERSION` to 14 and re-export the new types wherever `UpdateInfo` is re-exported in `lib.rs`.

**Step 4:** Run `cargo test -p vibe-proto`. Expected: PASS. Then run `cargo build --workspace`; fix any exhaustive `match` on `ClientMsg`/`ServerMsg` (vibed `conn.rs` can temporarily answer `GetUsageHistory` with `ServerMsg::UsageHistory(Default::default())`).

**Step 5: Commit** `feat(proto): usage limits and usage history messages (protocol 14)`.

---

### Task 2 🧩: Parse `rate_limit_event` (M.1)

**Files:**
- Modify: `crates/vibe-agent/src/chat.rs` (`LineInfo`, `feed`, the test at ~line 896)

**Step 1: Failing tests.** Replace the assertion at line 896 (it currently expects the event to be ignored) and add:

```rust
#[test]
fn rate_limit_event_is_reported() {
    let mut p = StreamParser::new();
    let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1798203600,"rateLimitType":"seven_day","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.19,"resetsAt":1798203600},"five_hour":{"utilization":0.625,"resetsAt":1798100000}}},"uuid":"u","session_id":"s"}"#;
    let (events, info) = p.feed(line);
    assert!(events.is_empty());
    let rl = info.rate_limit.expect("rate limit");
    assert_eq!(rl.status, "allowed");
    assert_eq!(rl.overage_status.as_deref(), Some("rejected"));
    assert_eq!(rl.overage_disabled_reason.as_deref(), Some("out_of_credits"));
    assert!(!rl.using_overage);
    assert_eq!(
        rl.windows,
        vec![
            RateWindow { kind: "five_hour".into(), used_bp: 6250, resets_at: Some(1_798_100_000) },
            RateWindow { kind: "seven_day".into(), used_bp: 1900, resets_at: Some(1_798_203_600) },
        ]
    );
}

#[test]
fn rate_limit_event_without_unified_windows_uses_its_own_type() {
    let mut p = StreamParser::new();
    let (_, info) = p.feed(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.91,"resetsAt":5}}"#);
    let rl = info.rate_limit.unwrap();
    assert_eq!(rl.windows, vec![RateWindow { kind: "five_hour".into(), used_bp: 9100, resets_at: Some(5) }]);
}

#[test]
fn bare_rate_limit_event_reports_nothing() {
    let mut p = StreamParser::new();
    assert_eq!(p.feed(r#"{"type":"rate_limit_event"}"#).1.rate_limit, None);
}
```

**Step 2:** Run `cargo test -p vibe-agent rate_limit`. Expected: FAIL (no field `rate_limit`).

**Step 3: Implement.**

```rust
/// A `rate_limit_event`: the account's plan limits after a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    pub status: String,
    pub overage_status: Option<String>,
    pub overage_disabled_reason: Option<String>,
    pub using_overage: bool,
    /// Sorted by kind.
    pub windows: Vec<RateWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateWindow {
    pub kind: String,
    /// Basis points (0.19 = 1900).
    pub used_bp: u32,
    pub resets_at: Option<u64>,
}
```

Add `pub rate_limit: Option<RateLimit>` to `LineInfo` (it stays `Default`/`Eq`). In `feed`: `Some("rate_limit_event") => info.rate_limit = rate_limit(&v),`. Then:

```rust
fn rate_limit(v: &Value) -> Option<RateLimit> {
    let r = v.get("rate_limit_info")?;
    let bp = |w: &Value| {
        w.get("utilization")
            .and_then(Value::as_f64)
            .filter(|u| u.is_finite() && *u >= 0.0)
            .map(|u| (u * 10_000.0).round() as u32)
    };
    let mut windows: Vec<RateWindow> = match r.get("unifiedWindows").and_then(Value::as_object) {
        Some(m) => m
            .iter()
            .filter_map(|(k, w)| Some(RateWindow {
                kind: k.clone(),
                used_bp: bp(w)?,
                resets_at: w.get("resetsAt").and_then(Value::as_u64),
            }))
            .collect(),
        None => match (str_field(r, "rateLimitType"), bp(r)) {
            (Some(kind), Some(used_bp)) => vec![RateWindow {
                kind,
                used_bp,
                resets_at: r.get("resetsAt").and_then(Value::as_u64),
            }],
            _ => Vec::new(),
        },
    };
    windows.sort_by(|a, b| a.kind.cmp(&b.kind));
    Some(RateLimit {
        status: str_field(r, "status").unwrap_or_default(),
        overage_status: str_field(r, "overageStatus"),
        overage_disabled_reason: str_field(r, "overageDisabledReason"),
        using_overage: r.get("isUsingOverage").and_then(Value::as_bool).unwrap_or(false),
        windows,
    })
}
```

Export `RateLimit` and `RateWindow` from `crates/vibe-agent/src/lib.rs`. Mention `rate_limit_event` in the module doc.

**Step 4:** Run `cargo test -p vibe-agent`. Expected: PASS.

**Step 5: Commit** `feat(agent): report Claude's rate_limit_event`.

---

### Task 3 📣: Notice from the chat runtime

**Files:**
- Modify: `crates/vibe-core/src/chat.rs` (`ChatNotice`, `read_stdout` ~line 542)
- Modify: `apps/vibed/src/server.rs` (`forward_chat` ~line 590, temporarily ignore the new variant)

**Step 1: Failing test** in `crates/vibe-core/src/chat.rs` tests (use the existing `ChatRuntime::new("s", ..., broadcast::channel(16).0)` helper at ~line 1218 and the fake-claude script pattern already used there). Feed a fake claude that prints a `system/init` line, then the rate-limit line from Task 2, then a `result`. Assert that a subscriber receives `ChatNotice::RateLimit { session_id: "s", limit }` with `limit.windows[0].used_bp == 1900`.

**Step 2:** Run `cargo test -p vibe-core rate_limit`. Expected: FAIL.

**Step 3: Implement.** Add the variant:

```rust
    /// The agent reported its account's plan limits.
    RateLimit {
        session_id: String,
        limit: vibe_agent::RateLimit,
    },
```

In `read_stdout`, right after `let (events, info) = lock(parser).feed(text);`:

```rust
            if let Some(limit) = info.rate_limit.clone() {
                let _ = self.notices.send(ChatNotice::RateLimit {
                    session_id: self.session_id.clone(),
                    limit,
                });
            }
```

(Send it even before `init_seen`; it isn't a chat log entry.) In vibed's `forward_chat`, add `Ok(ChatNotice::RateLimit { .. }) => {}` for now.

**Step 4:** Run `cargo test -p vibe-core`. Expected: PASS.

**Step 5: Commit** `feat(core): chat runtime announces rate limits`.

---

### Task 4 🛰️: vibed limits store + overage ledger (M.2)

**Files:**
- Create: `apps/vibed/src/limits.rs`
- Modify: `apps/vibed/src/lib.rs` (`mod limits;`), `apps/vibed/src/server.rs` (`State.limits`, `forward_chat`)

**Design:**
- `pub(crate) struct Limits { dir: PathBuf, tx: watch::Sender<UsageLimits> }`.
- `Limits::open(state_dir)` loads `<state>/usage/limits.json`; a missing or bad file means the default.
- `apply(&self, agent, &RateLimit, now)` merges the report into that agent's `AccountLimits`:
  - Each reported window replaces the same `kind`, and windows that weren't reported are kept.
  - Each window gets the sample `(now, used_bp)`. Samples older than 3 h are dropped, and the list is capped at 120.
  - `status`, `overage_*` and `using_overage` are set, along with `seen_at = now`.
  - When `using_overage` flips false→true: set `overage_since = Some(now)` and append `{"at":now,"agent":"claude","overage":true}` to `<state>/usage/overage.jsonl`. On true→false: clear `overage_since` and append `overage:false`.
  - Afterwards, persist the file (write to a temp file, then rename) and `send_replace` the new value.
- `subscribe() -> watch::Receiver<UsageLimits>`, `current() -> UsageLimits`.
- `pub(crate) fn overage_spans(state_dir, agent) -> Vec<(u64, Option<u64>)>` reads the ledger into `[start, end)` spans; an open span has `end = None`.

**Step 1: Failing tests** (`#[cfg(test)] mod tests` in `limits.rs`, `tempfile::tempdir()`):
- `apply_merges_windows_and_keeps_unreported`: apply five_hour then seven_day, and both are present and sorted.
- `samples_drop_after_three_hours`: apply at t=0 and t=4h, and only one sample remains.
- `overage_flip_writes_ledger_and_since`: false → true(t=100) → true(t=200) → false(t=300). The ledger has 2 lines, `overage_spans == [(100, Some(300))]`, and `overage_since` was `Some(100)` while it was on.
- `persists_and_reloads`: apply, reopen with `Limits::open`, and `current()` is equal.

**Step 2:** Run `cargo test -p vibed limits`. Expected: FAIL.

**Step 3: Implement** as designed. Then wire it in:
- Add `pub limits: Arc<crate::limits::Limits>` to `State`, created in `Server::bind` next to the updater from `config.state_dir`.
- In `forward_chat`: `Ok(ChatNotice::RateLimit { session_id, limit }) => { let agent = state.sessions.get(&session_id).map(|i| i.agent).unwrap_or_else(|_| "claude".into()); let st = Arc::clone(&state); let _ = tokio::task::spawn_blocking(move || st.limits.apply(&agent, &limit, now_secs())).await; }`. Check the actual `SessionInfo` field name for the agent.

**Step 4:** Run `cargo test -p vibed`. Expected: PASS.

**Step 5: Commit** `feat(vibed): plan limits store and overage ledger`.

---

### Task 5 📡: Relay limits to clients (M.4, second half)

**Files:**
- Modify: `apps/vibed/src/conn.rs` (spawn a forwarder next to `_update_info` ~line 263; a new `forward_limits` next to `forward_update_info` ~line 1088)
- Test: `apps/vibed/tests/usage.rs` (new; copy the daemon-in-a-tempdir harness used by `apps/vibed/tests/acp.rs`)

**Step 1: Failing integration test.**
1. Start a daemon with a fake `claude` agent (reuse the fake-claude script approach from the existing chat tests) that emits the rate-limit line during a turn.
2. Connect and `Hello`, then assert that a `ServerMsg::UsageLimits` push arrives **on connect** (empty accounts).
3. Send a chat message to a session, and assert that a second `UsageLimits` push has `accounts[0].windows` with seven_day at 1900.

**Step 2:** Run `cargo test -p vibed --test usage`. Expected: FAIL.

**Step 3: Implement.**

```rust
/// Push `UsageLimits` now and whenever they change.
async fn forward_limits(limits: Arc<crate::limits::Limits>, out: Out) {
    let mut rx = limits.subscribe();
    loop {
        let v = rx.borrow_and_update().clone();
        if !out.control(None, ServerMsg::UsageLimits(v)).await {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}
```

Spawn it with `AbortOnDrop` right after `_update_info`.

**Step 4:** Run `cargo test -p vibed --test usage`. Expected: PASS.

**Step 5: Commit** `feat(vibed): push usage limits to clients`.

---

### Task 6 📜: Price table and `[usage]` config (M.3, part 1)

**Files:**
- Modify: `crates/vibe-config/src/config.rs` (`UsageConfig`, `ModelPrice`, `ConfigFile.usage`, `Config.usage`)
- Create: `apps/vibed/src/usage/mod.rs`, `apps/vibed/src/usage/pricing.rs`

**Config** (`[usage]`):

```rust
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct UsageConfig {
    /// `[usage.prices.<model>]`: $/MTok overrides, keyed by model id
    /// (`claude-opus-5-5`) or a prefix of one.
    pub prices: BTreeMap<String, ModelPrice>,
    /// ntfy.sh topic for 90%/overage alerts; none: no ntfy.
    pub ntfy_topic: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    /// Default `input × 0.1`.
    pub cache_read: Option<f64>,
    /// Default `input × 1.25`.
    pub cache_write_5m: Option<f64>,
    /// Default `input × 2`.
    pub cache_write_1h: Option<f64>,
}
```

(`Config` derives `Eq`; drop `Eq` from `Config` or store the prices as strings. Dropping it is simpler, as long as nothing needs `Config: Eq`. Check with `cargo build`.)

**Pricing** (`pricing.rs`). The built-in table, in $/MTok as of 2026-12-21:

| prefix | input | output |
|---|---|---|
| `claude-opus-5-5` | 4 | 20 |
| `claude-opus-5` | 5 | 25 |
| `claude-opus-4` | 5 | 25 |
| `claude-sonnet-5` | 2 | 10 |
| `claude-sonnet-4` | 3 | 15 |
| `claude-haiku-4-5` | 1 | 5 |
| `claude-fable-5` | 10 | 50 |

The cache prices follow the defaults above.

```rust
pub struct Pricing { table: Vec<(String, ModelPrice)> } // longest prefix first, overrides before built-ins

impl Pricing {
    pub fn new(overrides: &BTreeMap<String, ModelPrice>) -> Self;
    /// `claude-opus-5-5[1m]` → `claude-opus-5-5`; aliases `opus`/`sonnet`/`haiku` → the current ids.
    pub fn normalize(model: &str) -> String;
    pub fn price(&self, model: &str) -> Option<&ModelPrice>;
    /// µ$ for these tokens; None if unpriced.
    pub fn cost_micros(&self, model: &str, t: &TokenCounts) -> Option<u64>;
}
```

`cost_micros` computes Σ tokens × $/MTok, which equals Σ tokens × price, in µ$ (1 MTok × $1 = 1,000,000 µ$). So for each kind, add `(tokens as f64 * price).round() as u64`.

**Step 1: Failing tests:**
- `normalize("claude-opus-5-5[1m]") == "claude-opus-5-5"` and `normalize("sonnet") == "claude-sonnet-5"`.
- `price("claude-opus-5-5")` is $4 and not Opus 5's $5 (longest prefix wins).
- An override for `claude-opus-5-5` wins over the built-in.
- `cost_micros("claude-opus-5-5", {input:10, output:1725, cache_read:213443, cache_write_1h:51170})` is `10*4 + 1725*20 + 213443*0.4 + 51170*8 = 40 + 34500 + 85377 + 409360 = 529277`. Cache read is 0.1 × $4 = $0.40; 1-hour cache write is 2 × $4 = $8.
- `cost_micros("mystery", …) == None`.
- A config test: `[usage.prices.claude-opus-5-5] input = 3.0, output = 15.0` parses.

**Step 2:** Run `cargo test -p vibe-config usage` and `cargo test -p vibed pricing`. Expected: FAIL.
**Step 3:** Implement.
**Step 4:** Run the tests. Expected: PASS.
**Step 5: Commit** `feat(vibed): API price table and [usage] config`.

---

### Task 7 🔍: Claude transcript scanner (M.3, part 2)

**Files:**
- Create: `apps/vibed/src/usage/claude.rs` (pure line → record parsing)
- Create: `apps/vibed/src/usage/store.rs` (incremental scan, buckets, persistence, query)
- Fixtures: `apps/vibed/tests/fixtures/usage/` (small hand-written `.jsonl` files)

**Record parsing** (`claude.rs`):

```rust
pub struct Record {
    pub key: u64,          // hash of message.id + requestId (dedup)
    pub at: u64,           // unix seconds from `timestamp` (RFC 3339)
    pub model: String,     // normalized
    pub project: String,   // basename of `cwd`
    pub tokens: TokenCounts,
}
/// `Ok(None)`: a line that isn't billable usage (user lines, `<synthetic>`, no usage).
/// `Err(())`: not JSON at all (counted as skipped).
pub fn parse_line(line: &str) -> Result<Option<Record>, ()>;
```

Each assistant line looks like this (seen on Claude Code 2.1.280):

```
{"type":"assistant","timestamp":"…Z","requestId":"req_…","cwd":"/home/…","message":{"id":"msg_…","model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":994,"cache_read_input_tokens":54358,"output_tokens":330,"cache_creation":{"ephemeral_1h_input_tokens":994,"ephemeral_5m_input_tokens":0}}}}
```

- Split cache writes using `cache_creation.ephemeral_{5m,1h}_input_tokens` when they're present. Otherwise all of `cache_creation_input_tokens` counts as 5m.
- Skip `model == "<synthetic>"`.
- The `project` for files under `subagents/` is still the line's `cwd`, which is correct.

**Store** (`store.rs`), persisted as `<state>/usage/claude.json`:

```rust
#[derive(Serialize, Deserialize, Default)]
struct Db {
    version: u32,                                  // 1; any other → rebuild from scratch
    files: BTreeMap<String, FileMark>,             // path → { offset, len, mtime }
    seen: HashSet<u64>,                            // dedup keys
    rows: BTreeMap<RowKey, (u64 /*messages*/, TokenCounts)>,
    skipped: u64,
}
// RowKey = (hour, model, project, overage) — serialize rows as a Vec for JSON.

pub struct UsageStore { root: PathBuf /* ~/.claude/projects */, path: PathBuf, state_dir: PathBuf, db: Mutex<Db> }

impl UsageStore {
    pub fn open(root, state_dir) -> Self;
    /// Read what's new in every `*.jsonl` under root (recursively). A file that shrank or whose mtime went
    /// backwards is re-read from 0 (dedup keeps counts right). Only complete lines are consumed (offset
    /// stops before a trailing partial line). Overage = record time inside an `overage_spans` span.
    pub fn scan(&self) -> io::Result<()>;
    pub fn query(&self, from_hour, to_hour, pricing: &Pricing) -> UsageHistory;
}
```

- Keep `scan` cheap: stat every file, and skip any whose `len == offset`. The first scan of 506 MB is a one-time cost; log how long it takes.
- Persist after each scan that changed anything (write to a temp file, then rename).

**Step 1: Failing tests.** Use fixture files written into a tempdir root:
- `dedups_repeated_message`: the same `message.id` + `requestId` written 3 times counts once.
- `resumes_from_offset`: scan, append 1 line, scan again, and only the new tokens are added.
- `partial_trailing_line_waits`: a line without `\n` isn't counted until it's completed.
- `buckets_by_utc_hour_model_project`: two messages in one hour plus one in the next gives 2 rows.
- `overage_spans_mark_rows`: write a ledger span covering the second message, and its row has `overage: true`.
- `bad_lines_counted`: a garbage line gives `skipped_lines == 1`.
- `query_prices_rows_and_lists_unpriced`.
- `shrunk_file_rescans_without_double_count`.

**Step 2:** Run `cargo test -p vibed usage::`. Expected: FAIL.
**Step 3:** Implement.
**Step 4:** Run the tests. Expected: PASS.
**Step 5: Commit** `feat(vibed): incremental Claude usage scanner with hourly buckets`.

---

### Task 8 🔌: `GetUsageHistory` handler

**Files:**
- Modify: `apps/vibed/src/server.rs` (`State.usage: Arc<UsageStore>`, `State.pricing`), `apps/vibed/src/conn.rs` (the `ClientMsg::GetUsageHistory` arm)
- Test: extend `apps/vibed/tests/usage.rs`

**Step 1: Failing test.** Point the daemon's transcript root at a tempdir holding a fixture `.jsonl` (`with_transcript_root`; build `UsageStore` from the same root). Request `GetUsageHistory { from_hour: 0, to_hour: u64::MAX }`, and assert the rows and the cost.

**Step 2:** Run the test. Expected: FAIL.

**Step 3: Implement.** The handler runs `spawn_blocking(move || { store.scan()?; Ok(ServerMsg::UsageHistory(Box::new(store.query(from, to, &pricing)))) })`. Only one scan runs at a time, which the store's `Mutex` guarantees. With no transcript root (tests, or no `~/.claude`), it returns an empty history.

**Step 4:** Run the test. Expected: PASS.

**Step 5: Commit** `feat(vibed): serve usage history`.

---

### Task 9 🔔: ntfy alerts at 90% and on overage (part of M.5)

**Files:**
- Modify: `apps/vibed/src/limits.rs`

**Design:** `apply` returns `Vec<Alert>`. An alert is a window that crossed from below 9000 bp to ≥ 9000 bp, or overage that turned on. Each alert fires once per window per `resets_at`. The marker `alerted: BTreeMap<String /*kind*/, u64 /*resets_at*/>` is stored in limits.json, so restarts don't re-alert.
- If `config.usage.ntfy_topic` is set, the caller in `forward_chat` POSTs `https://ntfy.sh/<topic>` using `curl` as a child process. vibed has no HTTP client and must not gain a heavy one. The process is spawned off the async thread, it's fire-and-forget, and a failure only logs.
- The GUI also raises its own in-app notice from the pushed limits (Task 11).

**Step 1: Failing tests:**
- `alert_once_per_window_reset`: 8000 → 9100 (alert) → 9500 (none) → a new `resets_at` and 9200 (alert).
- `overage_on_alerts`.

**Steps 2–5:** Run (FAIL), implement, run (PASS). **Commit** `feat(vibed): ntfy alerts for 90% limits and overage`.

---

### Task 10 🧮: GUI logic (pure, unit-tested) (M.5/M.6)

**Files:**
- Create: `apps/vibe-gui/src/logic/usage.rs`; add `pub mod usage;` to `apps/vibe-gui/src/logic/mod.rs`

**Functions**, all of which take `now`, plus a tz where needed (`&impl chrono::TimeZone`, like `relative_time_in`):

```rust
pub enum Tone { Ok, Warn, Hot, Overage, Stale }
pub fn worst_window(a: &AccountLimits) -> Option<&LimitWindow>;          // highest used_bp
pub fn tone(a: &AccountLimits, now: u64) -> Tone;                       // Overage if using_overage; Hot ≥9000; Warn ≥7500; Stale if now-seen_at > 30 min (only dims)
pub fn pill_label(a: &AccountLimits) -> String;                          // "Claude  5h 62% · wk 19%" | "Claude  Overage"
pub fn window_label(kind: &str) -> &str;                                 // five_hour→"5h", seven_day→"wk", seven_day_opus→"wk Opus", else kind
pub fn pace_eta(w: &LimitWindow, now: u64) -> Option<u64>;              // least-squares slope over samples in the last 60 min (≥2 samples, ≥5 min span, slope>0) → unix secs when 10000 bp is reached; None if after resets_at
pub fn overage_note(a: &AccountLimits) -> Option<String>;                // "No extra usage — you'll be stopped at 100%." when overage_status is rejected/disabled and not using
pub fn overage_cost_since(h: &UsageHistory, since_hour: u64) -> u64;     // Σ cost of rows with overage=true

pub enum Range { Week { offset: i32 }, Month { offset: i32 } }            // 0 = current, -1 = previous…
pub fn range_bounds(r: Range, now: DateTime<Tz>) -> (DateTime<Tz>, DateTime<Tz>); // Monday 00:00 → next Monday; 1st → 1st
pub fn range_hours(r, now, tz) -> (u64, u64);                            // for GetUsageHistory
pub struct DayBar { pub date: NaiveDate, pub by_model: Vec<(String, u64 /*µ$*/)>, pub overage_micros: u64, pub tokens: TokenCounts }
pub fn day_bars(h: &UsageHistory, r, now, tz) -> Vec<DayBar>;           // one per day in range, empty days included
pub struct Totals { pub tokens: u64, pub cost_micros: u64, pub overage_micros: u64, pub plan_micros: Option<u64>, pub value_x10: Option<u64> }
pub fn totals(h, r, now, tz, plan_monthly_usd: Option<f64>) -> Totals;  // plan prorated: monthly × days_in_range / days_in_month (week: × 7 / 30.44)
pub fn breakdown(h, by: Breakdown /*Project|Model|Agent*/) -> Vec<(String, TokenCounts, Option<u64>)>; // sorted by cost desc
pub fn money(micros: u64) -> String;                                     // "$1,234.56", "$0.49"
pub fn tokens_short(n: u64) -> String;                                   // "12.3M", "840K"
```

**Step 1: Failing tests.** At least one per function. Pin the edge cases with `chrono::FixedOffset` and a DST-crossing `chrono_tz`-free check (use `FixedOffset::west_opt(6*3600)` for CST):
- An hour at 05:30 UTC lands on the previous CST day.
- Week bounds from a Sunday start on the Monday before.
- A pace with flat samples gives `None`; a steady rise gives the right ETA; an ETA past `resets_at` gives `None`.
- `pill_label` renders the overage label, and windows are ordered 5h then wk.
- `value_x10` for $1,280 API-equivalent against a $200 plan over a full month is 64 ("6.4×").

**Steps 2–5:** Run (`cargo test -p vibe-gui logic::usage`, FAIL), implement, run (PASS). **Commit** `feat(gui): usage meter logic`.

---

### Task 11 🚦: GUI `UsageCenter`, top-bar pill and drop-down (M.5)

**Files:**
- Create: `apps/vibe-gui/src/usage.rs` (entity + `render_pill`, `render_panel`), `mod usage;` in `apps/vibe-gui/src/lib.rs`
- Modify: `apps/vibe-gui/src/app.rs`:
  - create the entity next to `self.updates`;
  - in `on_events` (~line 463), route `ServerMsg::UsageLimits` to `usage.on_limits`;
  - call `set_backend` on connect and disconnect, like updates (~line 482);
  - in `render_top_bar` (~line 634), draw the pill before the update pill;
  - add a `usage_panel: bool` flag and render the panel overlay like `update_panel` (~line 1481).
- Modify: `apps/vibe-gui/src/settings.rs`: `UsageSettings { plan_name: String, plan_monthly_usd: Option<f64>, show_pill: bool /*default true*/ }` on `Settings.usage` (`#[serde(default)]`).

**`UsageCenter`** follows `UpdateCenter`'s shape:
- Fields: `backend: Option<Backend>`, `limits: UsageLimits`, `history: Option<UsageHistory>`, `range: Range`, `loading: bool`, `error: Option<String>`, `history_task: Option<Task<()>>`, `alerted: HashSet<(String, u64)>`.
- `on_limits(l)`: store the limits; for any window crossing 90%, or overage turning on, that isn't already in `alerted`, emit `UsageEvent::Alert(String)`. The app shows it with its existing `notice` banner (`app.rs:374` pattern).
- `refresh_history(cx)`: `backend.request(ClientMsg::GetUsageHistory{..range_hours..})`, the same pattern as `UpdateCenter::check`.
- `set_panel_open(bool)`: while it's true, a 2-minute timer calls `refresh_history`.

**The pill** is hidden when `limits.accounts` is empty or `show_pill` is off.
- One pill per account: a colored dot from `tone` (success/warning/danger theme colors, orange for overage) plus `pill_label`. `.opacity(0.6)` when it's Stale.
- The tooltip says "as of {relative_time_in(seen_at)}". Clicking it toggles `usage_panel`.

**The drop-down panel**, a card anchored under the top bar like `updates::render_panel`:
- Per account: one `gpui_component::progress::Progress` bar per window, with the label, %, and "resets {local time}" (`chrono::Local`; today: `3:40 PM`, otherwise `Thu 9:00 AM`).
- The pace line under the worst window: "At this pace: 100% around 3:40 PM", or "Pace: steady".
- Overage block: if `using_overage`, "In overage since 2:10 PM — ~$4.12 so far". The cost comes from `history` (fetch from `overage_since`'s hour when the panel opens). Otherwise show `overage_note`.
- "{n} sessions working": count the workspace's sessions with `SessionStatus::Working`. Pass the count in from `app.rs` (the app has the session list via the workspace).
- A "Full usage →" button that opens Settings at `Section::Usage` (add a `SettingsView::open_at(Section)`, or reuse whatever opens Settings → Updates from the update panel).

**Verify:** `cargo build -p vibe-gui`, then a screenshot with the existing screenshot script (`scripts/update-shot.sh` is the model; add a `--usage` fixture mode if the script supports injected state, or else verify on the PR installer).

**Commit** `feat(gui): usage pill and limits drop-down`.

---

### Task 12 📊: Settings → Usage (M.6)

**Files:**
- Create: `apps/vibe-gui/src/settings_view/usage.rs` (`impl SettingsView { pub(super) fn render_usage(...) }`)
- Modify: `apps/vibe-gui/src/settings_view/mod.rs`:
  - add `Section::Usage` to the enum and `ALL` (the array size becomes 10), placed after `Agents`;
  - label "Usage", icon `Lucide::ChartColumn` (or the closest available);
  - hold an `Entity<UsageCenter>`, passed in like `updates`;
  - when the section opens, call `set_panel_open(true)` + `refresh_history`; when it closes, `set_panel_open(false)`.

> Before drawing the chart, invoke the `dataviz` skill (palette, stacked-bar spec, tooltip rules).

**Layout** (top to bottom):
1. **Range bar:** a `Week | Month` segmented control, ◀ ▶ buttons that change `offset` (▶ is disabled at 0), and the range label ("Dec 15 – 21" / "December 2026"). It also shows "Updated {relative}" and a refresh button.
2. **Tiles** (an `h_flex` of cards):
   - Tokens;
   - API-equivalent;
   - Plan cost, with an inline `Input` for the monthly $ plus a plan-name field, saved through `app_settings::change`;
   - Value, as "6.4×" (hidden without a plan price);
   - Overage (only when it isn't zero, in an orange tone).
3. **Chart:**
   - One column per `DayBar`, its height proportional to that day's cost relative to the max. Segments are stacked per model, with a stable color per model from the dataviz palette, plus an orange overage cap.
   - X labels show the weekday (week view) or the day number (month view). Hovering a column gives a tooltip with the date, cost, and tokens by kind.
   - Build it with plain `div`s. There's no chart crate.
4. **Breakdown tabs:** By project / By model / By agent. Each is a table with name, tokens, cost and a share bar, sorted by cost.
5. **Footer:**
   - "{skipped} log lines skipped" when it isn't zero;
   - "No price for: {models} — add `[usage.prices.<model>]` to ~/.vibe/config.toml";
   - the empty state "No Claude usage found in ~/.claude/projects on {host}."

**Verify:** `cargo build -p vibe-gui` and a screenshot.

**Commit** `feat(gui): Settings → Usage with history, API-equivalent cost and breakdowns`.

---

### Task 13 ✅: Full verification and hand-off (M.7)

1. Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. All must be green; paste the summary into the progress log.
2. Real smoke on the server:
   - run `vibed` against a temp state dir with the real `~/.claude/projects`;
   - time the first full scan (506 MB) and a rescan;
   - sanity-check one day's totals against a hand-sum done with `jq` over that day's lines;
   - then delete the temp dir.
3. Real smoke of the limits: run a chat turn in a dev session, and check that `~/.vibe/usage/limits.json` (temp state) fills and the GUI pill shows it.
4. Update the tracker table and progress checks in `2026-12-21-usage-meter.md`, then commit (`docs: usage meter progress`).
5. Push the branch, then tell the user to open a PR from the Vibe IDE Merge panel. Per this session's rules, we don't open the PR ourselves. Send the installer link and the `gh run download` command via ntfy once the PR build comment appears.
