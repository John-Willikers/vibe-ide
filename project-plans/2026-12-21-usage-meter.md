# 📊 Vibe IDE: Usage Meter, Plan

> Author: John-Willikers. Times are America/Chicago. Branch: `vibe/8f6f18c2`.
> Goal: see how hard you're leaning on your agent plans, live, so you can open session #4 or ease off. A small top-bar pill shows the plan limits and any overage. Settings → Usage shows weekly and monthly history with what it would have cost on the API.

## 🧭 Design (agreed with the user)

### 🏗️ Data sources (vibed)
- **Live limits come from Claude Code's `rate_limit_event`.** It shows up in stream-json on every run. A real sample:
  `{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1798203600,"rateLimitType":"seven_day","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.19,"resetsAt":1798203600}}}}`
  - `crates/vibe-agent/src/chat.rs` reports it in `LineInfo.rate_limit` (not a chat log entry). Today the parser drops it.
  - vibed keeps one latest snapshot per account. The snapshot holds each window's utilization and reset time, plus `status`, `overageStatus`, `overageDisabledReason`, `isUsingOverage` and `seen_at`.
  - The snapshot is published on a watch channel. Each connection relays it to its GUI, the same pattern as `updates.rs`.
  - The snapshot is saved to `~/.vibe/usage/limits.json`, so it survives restarts.
  - **Updates are passive only (the user picked option A).** There is no polling of private endpoints. When everything is idle, the GUI shows "as of N min ago".
- **History comes from the agents' own local logs (the user picked option A).**
  - Claude: `~/.claude/projects/**/*.jsonl`, the assistant messages. For each message we take the timestamp, model, input, output, cache-write and cache-read tokens, and the project dir.
  - Messages are deduplicated by message id (+ request id), because a streamed message is written more than once.
  - Usage rolls up into **hourly UTC buckets** of agent × model × project × overage, cached at `~/.vibe/usage/claude.json`. The GUI rolls the hours up into local days (the user's PC is on Chicago time), so the server needs no tz database.
  - Each file keeps a read offset, so a rescan reads only the new lines.
  - A scan runs when a GUI asks, and every ~2 min while the panel is open.
  - The `UsageSource` trait lets Codex (`~/.codex/sessions`) and others plug in later. Codex and Gemini are not installed on the server today, so Claude ships first.
- **The price table maps each model to $/MTok** for input, output, cache write and cache read. It is built in, can be overridden in `config.toml` `[usage.prices]`, and drives the API-equivalent cost.
- **The overage ledger** lives in `~/.vibe/usage/overage.jsonl`. We append a start or stop line whenever `isUsingOverage` flips. Overage cost is the API-equivalent cost of the tokens used inside those spans.

### 📡 Protocol (append-only; was 13 → 14, now 17 after merging master at 16)
- `UsageLimits { accounts: Vec<AccountLimits> }`: vibed pushes it on every change and on connect.
- `GetUsageHistory { from_hour, to_hour }` returns `UsageHistory { rows: Vec<UsageRow>, skipped_lines, unpriced_models, scanned_at }`.
- Plan name and price are a GUI setting (`Settings.usage`). `[usage]` in `config.toml` holds price overrides and the ntfy topic.

### 🚦 Quick view (GUI top bar)
- The pill sits next to the update pill and reads `Claude  5h 62% · wk 19%`. Its color follows the fullest window: 🟢 < 75%, 🟡 75–90%, 🔴 > 90%. The pill dims when the data is stale, and its tooltip says "as of …".
- **Overage**: when `isUsingOverage` is true, the pill turns orange and reads "Overage". The drop-down shows when overage started and the estimated overage cost so far. When overage is off or out of credits, it says "No extra usage — you'll be stopped at 100%."
- **The drop-down** has:
  - one bar per window, with its reset time;
  - a **pace line** ("at this pace you hit 100% ~3:40 PM"), computed from the recent utilization slope;
  - the number of sessions working now;
  - a "Full usage →" link.
- **Notifications**: a desktop toast, plus optional ntfy, fire once per window when it crosses 90%, and once when overage starts.

### 📊 Settings → Usage
- **Range**: Week | Month, with ◀ ▶ to step back. Weeks run Monday to Sunday, and days are cut at Chicago midnight.
- **Tiles**: total tokens, API-equivalent cost, what you paid (the plan price prorated over the range), the value multiple, and the overage cost (shown only when it isn't zero). The plan price is an inline field, and the value tile hides when it's unset.
- **Chart**: a daily bar of API-equivalent $, stacked by model, with an orange cap for overage. Hovering a bar shows the tokens by type and the cost.
- **Breakdowns**: tables by project, by model and by agent.
- **Errors**: lines that fail to parse are skipped and counted in the footer. Unpriced models show "—" with a "set price" hint. With no `~/.claude`, the panel shows an empty state that explains why.

### ✅ Testing
- Scanner fixtures cover dedup, resuming from an offset, local-midnight day rollup in the GUI and cost math.
- A recorded `rate_limit_event` drives the parser and the overage-ledger tests.
- The pill color, pace math and staleness live in pure `logic/` functions, with unit tests.
- Finally, a manual run on the user's Windows PC with the per-PR installer.

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| M.1 | 🧩 `rate_limit_event` → `LineInfo.rate_limit` (vibe-agent) + tests | ✅ |
| M.2 | 🛰️ vibed limits store: per-account snapshot, watch channel, `limits.json`, overage ledger | ✅ |
| M.3 | 📜 vibed usage scanner: Claude jsonl reader, dedup, offsets, hourly buckets, price table, config | ✅ |
| M.4 | 📡 Protocol 14: `UsageLimits`, `GetUsageHistory`/`UsageHistory`, transport + codec tests | ✅ |
| M.5 | 🚦 GUI pill + drop-down (bars, resets, pace, overage, sessions working) + 90%/overage notifications | ✅ |
| M.6 | 📊 GUI Settings → Usage (range, tiles, chart, breakdowns, plan price) | ✅ |
| M.7 | ✅ Full test pass, clippy/fmt, screenshots, PR installer on the user's PC | 🟡 (tests + server smoke ✅; installer run on the PC is yours) |

## 🔎 Progress checks
- 2026-12-21 22:47 CST (branch `vibe/222370f3`): ✅ usage meter feature-complete. Tasks 7–12 committed (`825e6af` GUI logic, `c35150d` scanner, `3a0d756` history handler, `0a95cd8` ntfy alerts, `fb8dba1` pill + drop-down, `96c531e` Settings → Usage, plus `scripts/usage-shot.sh`). `cargo fmt`/clippy clean; `cargo test --workspace`: 64 suites, 1157 passed, 0 failed (run with `VIBE_HOOK_*` unset — inside a Vibe session those leak into `hooked_agents_get_settings_env…`). Real smoke on the server (release): first scan of 560 MB `~/.claude/projects` 1.0 s, rescan 1.8 ms; Dec 21 UTC totals match an independent hand-sum exactly (5,704 messages, every token kind). Deviation: dedup adds per-kind deltas, because early streamed copies of a message carry a partial `output_tokens`. Known gap: a message scanned before its overage span reaches the ledger stays non-overage. Next: merge from the Vibe IDE Merge panel and try the PR installer on the PC.
- 2026-12-21 17:40 CST: 🔀 merged master (file edits, dictation tidy, server setup; protocol 16) into this branch. Our usage messages now come after master's, and the protocol is **17**. Full workspace tests, clippy and fmt are green. Also fixed (`9a9c5af`): a session showed Idle while Claude worked on a turn it started itself after a background task.
- 2026-12-21 16:45 CST: 🛰️ Tasks 2–5 done and reviewed. Claude's rate-limit events are parsed (empty or junk events are ignored, readings capped), the chat runtime announces them, and vibed keeps a per-account limits store (`limits.json`, overage ledger, 3 h of samples that reset with the window) and pushes `UsageLimits` to every client on connect and on change. Now on Tasks 6+7 (price table + transcript scanner).
- 2026-12-21 15:45 CST: 🧱 Task 1 (protocol 14 types) done, spec + quality reviewed; TokenCounts math made saturating. Now on Tasks 2+3 (parse `rate_limit_event`, chat notice).
- 2026-12-21 15:20 CST: 🗺️ implementation plan written: [2026-12-21-usage-meter-implementation.md](2026-12-21-usage-meter-implementation.md) (13 TDD tasks). Changed one design detail: buckets are hourly UTC, and the GUI rolls them up into local days. Waiting on the user to pick how to execute.
- 2026-12-21 14:52 CST: 📝 the design was agreed with the user in brainstorming (plan limits + overage in the quick view, history + API-equivalent cost in Settings, logs as the history source, passive limits only). Plan written. Next: M.1.
