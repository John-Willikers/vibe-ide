# 🚀 Vibe IDE: Server Onboarding, Claude Code Login and Git Connectors, Plan

> Author: John-Willikers. Times are America/Chicago. Branch: `vibe/6cd0abcd` (Vibe IDE session branch; merged from the Merge panel).
> Goal: point Vibe IDE at a server and it walks you through everything. It installs Claude Code and logs you in, connects your GitHub account once (shared by the app **and** by git, `gh` and the agents on the server), and later lets you browse and create repos and watch each session's Actions runs. The connector layer is generic, so GitLab (or anything else with OAuth) plugs in later without a rewrite.

## 🧭 Design

### 1. 🩺 Server readiness ("Setup" checklist)
- On connect, `vibed` runs a **readiness probe** and pushes `ServerReadiness{items}` (new protocol message, append-only, protocol 13 → 16 (master took 14 and 15 meanwhile)). Each item has an id, a state (`ok`, `missing`, `needs_login`, `outdated`, `error`), a one-line detail and an optional fix action:
  - `git` (version, `user.name`/`user.email` set?)
  - `node` / `npx` (needed only by the ACP presets)
  - `claude`: installed? (`find_in_path` on the login-shell PATH, which covers `~/.local/bin`) and logged in? (`claude auth status --json` → `loggedIn`, `authMethod`, `email`)
  - `gh`: installed? logged in? (`gh auth status`)
  - One entry per connector account (see §3)
- The GUI shows a **Setup** panel. It opens by itself the first time a host has anything not `ok`, and lives in Settings → **Server setup**. A small top-bar dot shows when something needs attention.

### 2. 🤖 Claude Code: install and login
- **Install:** the "Install Claude Code" button runs `curl -fsSL https://claude.ai/install.sh | bash` (the official native installer, which puts it in `~/.local/bin` with no Node needed). Output streams into the panel. Re-probe afterwards. If `claude` exists but is old, the button becomes `claude update`.
- **Login:** the "Log in to Claude" button opens a **utility terminal tab** (a PTY on the server with no worktree and no agent tracking) running `claude auth login`. On a headless server Claude prints a sign-in URL and waits for a code:
  1. The URL in the terminal is clickable and opens in your Windows browser.
  2. You sign in on claude.ai and copy the code it shows.
  3. You paste it into the terminal tab. Done.
  - The panel also offers "Use Console (API billing)" (`--console`). For CI-style boxes it offers "Long-lived token" (`claude setup-token`).
  - When the tab exits, `vibed` re-probes and the checklist ticks green with your email. Nothing about Claude's credentials passes through Vibe IDE; Claude stores them itself in `~/.claude/`.
- The same utility terminal is reusable for any "run this once on the server" fix (e.g. `git config --global user.email …`).

### 3. 🔌 Connector system (the open OAuth layer)
- New crate **`vibe-connect`** with a `Connector` trait. Each provider implements:
  - `id()` / `display_name()` / `default_host()` (e.g. `github.com`; self-hosted hosts are allowed)
  - `start_login(host, scopes) -> DeviceCode{user_code, verification_uri, interval, expires_in}` and `poll_login(..) -> Pending | Token`
  - `refresh(token)` (GitHub OAuth App tokens don't expire, but GitLab and GitHub App tokens do)
  - `whoami(token) -> Account{login, name, avatar_url, scopes}`
  - `install_for_cli(token)`: share the login with the server's tools (see §4)
  - Capability methods returning `Unsupported` by default: `list_repos`, `create_repo`, `ci_runs_for_branch`, `ci_run_logs`, `rerun`, `pull_request_for_branch`…
- **Why device flow:** the GUI is on Windows and the daemon is on a server with no browser and no public callback URL. The **OAuth 2.0 Device Authorization Grant** needs neither: Vibe shows a code, you type it at `github.com/login/device`, and the server polls until approved. GitHub supports it for OAuth Apps (after you tick "Enable Device Flow"), and GitLab supports it from 17.1 (the app needs the `device_code` grant type). Device flow needs no client secret, so no secret ships in the binary.
- **Token storage:** on the server only, at `~/.vibe/connectors/<provider>@<host>.toml`, mode `0600`, owned by the user. The GUI never sees a token; it gets `Account` info and capability results over the existing connection. Logout revokes the token where the provider allows and deletes the file.
- **Protocol (16):** `ListConnectors`, `ConnectorLogin{provider, host}` → `ConnectorDeviceCode{…}` → `ConnectorAccount{…}` (pushed when approved, expired or denied), `ConnectorLogout`, plus the capability requests in §5.

### 4. 🐙 GitHub connector (first implementation)
- **No OAuth App of our own (user decision, 2026-12-21).** The GitHub connector logs in *through the server's `gh`*: `gh auth login --web` already runs GitHub's device flow with gh's own OAuth App. `vibed` drives it, picks the one-time code out of its output and shows it in the GUI. The connector then reads the token with `gh auth token`. A `client_id` setting stays possible later if we ever want our own app.
- **Scopes:** `repo`, `workflow`, `read:org`, `gist`, `read:user`, `user:email`. `delete_repo` is requested only later, if we ever add repo deletion.
- **Two ways in:**
  1. **"Connect GitHub"**: `gh`'s device flow, driven by `vibed`. Vibe shows the 8-character code big, with Copy and "Open github.com/login/device" buttons.
  2. **"Use the server's existing gh login"**: if `gh auth status` is already logged in (it is on this server), adopt `gh auth token` with one click. There's nothing to type.
- **Shared with the server (the "access on the server as well as here" part):** since the login *is* gh's, `gh` and anything the agents run with `gh` already use the same account. `install_for_cli` then runs:
  - `gh auth setup-git`, so plain `git push`/`git clone` over HTTPS authenticate through gh's credential helper. Agents in sessions push without any extra setup.
  - If `git user.name`/`user.email` are unset, it offers to fill them from the account (`login` and the primary or noreply email).
- Existing `gh`-based features (Open PR in merge.rs, the update fetcher) keep working unchanged. They gain a better "not logged in" fix button that jumps to Connect GitHub.

### 5. 📦 GitHub features (built on the connector)
- **Accounts:** Settings → **Accounts** lists connected providers (avatar, login, host, scopes, "also used by gh/git on the server" ✓), with Connect / Reconnect / Log out.
- **Repos:**
  - "Clone from GitHub…" in the project list: a searchable list of your repos and your orgs' repos; it clones into `~/vibed/<name>` and adds the project.
  - "New repository…": name, description, private/public, README/.gitignore/license templates, owner (you or an org). It creates it on GitHub, clones it and opens it as a project.
  - "Publish to GitHub…" for a local project with no remote: it creates the repo, adds `origin` and pushes.
- **Session Actions panel:** each session knows its branch. A new **Checks** tab in the session view shows:
  - The PR for the branch (number, state, review status, link) if one exists.
  - The workflow runs for the branch's head commit: name, status, duration, and live updates. `vibed` polls every 15 s while the tab is open (and every 60 s for a badge otherwise), using ETags so polling is cheap on the rate limit.
  - Each run expands to its jobs and steps; a failed job shows the tail of its log, with "Open on GitHub", "Re-run failed jobs" and "Send failure to the agent" (it pastes the failing step's log into the session's chat or terminal so Claude can fix it).
  - A badge on the session tab (🟡 running, ✅ passed, ❌ failed) and an ntfy-style desktop notice when a run finishes.
- Rate limits: one shared HTTP client per account in `vibed` with conditional requests, a backoff on `403`/`429`, and the remaining quota shown in Accounts.

### 6. 🦊 Later providers (out of scope now, designed for)
- **GitLab** (gitlab.com or self-hosted): device flow, `glab auth login --stdin` plus the git credential helper for `install_for_cli`, Pipelines mapped onto the same `ci_runs_for_branch` shape, and MRs onto `pull_request_for_branch`.
- Bitbucket, Gitea/Forgejo, Azure DevOps: same trait. Any provider without device flow can use a "paste a personal access token" login, which the trait also supports.

## 🗂️ Tasks
**Milestone A: get a fresh server working (do first)**
| # | Task | Status |
|---|---|---|
| A.1 | 🩺 Readiness probe in `vibed` (git, node, claude + `auth status --json`, gh), `ServerReadiness` protocol message, re-probe on demand and after fixes | ✅ |
| A.2 | 🖥️ Utility terminal tab: a server PTY with no worktree that runs a given command and reports its exit to `vibed` | ✅ |
| A.3 | 🤖 Claude Code install (native installer, streamed output) and login (`claude auth login` in a utility tab, `--console` and `setup-token` options) | ✅ |
| A.4 | 🧾 GUI Setup panel: auto-open on first connect when something's missing, Settings → Server setup, top-bar attention dot | ✅ |

**Milestone B: connectors and GitHub login**
| # | Task | Status |
|---|---|---|
| B.1 | 🔌 `vibe-connect` crate: `Connector` trait, device-flow login, accounts hub; Milestone C methods declared | ✅ |
| B.2 | 🐙 GitHub connector: device login driven through `gh auth login --web`, "use existing gh login", whoami | ✅ |
| B.3 | 🔗 Share with the server: `gh auth setup-git`, offer git name/email | ✅ |
| B.4 | 📡 Protocol 14 connector messages + Settings → Accounts UI (device-code card, Copy and Open buttons, account rows) | ✅ |

**Milestone C: full GitHub integration (eventually)**
| # | Task | Status |
|---|---|---|
| C.1 | 📚 Repos: Clone from GitHub, New repository, Publish to GitHub | ⬜ |
| C.2 | ✅ Session Checks tab: PR status, workflow runs/jobs/steps, live polling with ETags, failed-log tail | ⬜ |
| C.3 | 🔁 Actions: Re-run failed jobs, Open on GitHub, Send failure to the agent; tab badges and finish notices | ⬜ |

**Throughout**
| # | Task | Status |
|---|---|---|
| T.1 | 🧪 Tests: fake `claude`/`gh` for the probe, setup terminals and device login (approved, denied, cancelled); repos/runs fakes come with Milestone C | ✅ (A and B) |
| T.2 | 🧑‍💻 Manual end-to-end on the user's Windows PC against this server (and once against a fresh throwaway user account to prove the from-zero path) | 🟡 (Xvfb run with fakes ✅; the PC run is the user's) |

## ❓ Decisions I made (shout if you want different)
- **Device flow, not a browser redirect.** It's the only flow that works cleanly with GUI-on-Windows and daemon-on-a-server, and it needs no secret.
- **Tokens live on the server, never in the GUI.** The server is where git, gh and the agents use them.
- **Log in through `gh`, no OAuth App of our own** (user's call). One-click "use existing gh login" covers servers that are already set up, like this one.
- **Claude login stays Claude's own `claude auth login`** in a terminal tab. We never handle Anthropic credentials.
- **Scope for this session: Milestones A and B.** Milestone C is a separate, later session, so B leaves the `Connector` trait with C's capability methods declared (returning `Unsupported`) and the protocol shapes noted, ready to fill in.

## 🔎 Progress checks
- 2026-12-21: 🔎 explored the code and the server.
  - `vibed` already finds tools on the login-shell PATH (`agent_env::find_in_path`), and `merge.rs`/`updates.rs` already shell out to `gh`. The GUI only has an `npm i -g` install hint for missing agents.
  - This server has Claude Code 2.1.280 (`claude auth status --json` works and reports `loggedIn`) and `gh` 2.86 logged in as John-Willikers with `repo, workflow, read:org, gist`.
  - Confirmed that GitLab supports the device grant from 17.1. Plan written; waiting for the user's go before starting A.1.
- 2026-12-21: 🙋 User: no OAuth App; build A and B now, and keep C ready for a later session. Plan updated (GitHub login goes through `gh`'s own device flow). Starting A.1.
- 2026-12-21 (afternoon CST): 🛰️ daemon side of A and B is done. Protocol 14 is in, and the backend tests pass (vibe-proto, vibe-core, vibe-connect, vibed, including the new `tests/setup.rs` end to end with a fake `claude` and `gh`).
  - 🧪 Checked on the server: `gh auth login --web` without a TTY prints `! First copy your one-time code: XXXX-XXXX` and the device URL, then waits. `claude auth login` in a PTY prints a long sign-in URL and `Paste code here if prompted >`. The daemon picks that URL out of the output (`ToolTerminal.link`) so the app can show an "Open sign-in page" button: the URL wraps in the terminal and is hard to click.
  - 🔑 Tokens: GitHub's token stays in gh's own store (gh is the login). A Vibe-owned `0600` token store comes with the first provider that isn't CLI-backed (GitLab via HTTP), so it isn't built yet.
  - 🛤️ `~/.local/bin` is now always on the agent PATH, so a Claude Code installed after `vibed` started is found without a restart.
  - Next: the app (Setup panel, setup terminal, Accounts).
- 2026-12-21 (evening CST): 🖥️ app side done; Milestones A and B are complete.
  - 🧾 Settings → **Server setup**: a checklist with a fix button per item, opening by itself on connect when git, Claude Code or its login needs fixing. A top-bar pill reads "Setup: N to fix". Fixes run in a setup terminal embedded under the list, with an **Open sign-in page** button (the link the daemon found) and Stop/Close. git name and email are set with an inline form.
  - 👤 Settings → **Accounts**: GitHub with Connect, a big device code with Copy code, Open GitHub and Cancel, then the account (name, @login, scopes), "git pushes as this account" (or **Use it for git**), and Log out (asks twice: it logs the server's gh out too).
  - 🔀 The app now owns one terminal router for the connection, shared by the workspace's session terminals and the setup terminal, so every PTY channel reaches its view.
  - 🧪 `scripts/setup-shot.sh` (Xvfb, fake claude/gh) runs the whole flow: auto-open, login through the terminal with a pasted code, GitHub device login, git identity saved, all green, pill gone. The full workspace test suite passes (904 tests; `vibe-watch` has a timing flake under full-suite load, unrelated, passes alone). clippy is clean. `settings-shot.sh`/`update-shot.sh` nav coordinates were moved for the two new sections.
  - 🔭 Ready for Milestone C (separate session): `vibe-connect::Connector` already declares `list_repos`, `create_repo`, `pull_request_for_branch`, `ci_runs_for_branch`, `ci_run_log`, `ci_rerun_failed` (default `Unsupported`). The GitHub connector fills them in with `gh api`, and protocol 15 adds the requests.
- 2026-12-21: 🔀 merged master (file edits took protocol 14, dictation tidy took 15). Server setup and connectors are now **protocol 16**, appended after master's messages. 935 tests pass, clippy is clean, and `setup-shot.sh` is all green again.
