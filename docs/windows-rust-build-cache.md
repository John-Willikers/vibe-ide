# Rust build cache on Windows (for Claude to set up)

Instructions for Claude Code on a Windows PC with a Dev Drive, to make
parallel Rust/Bevy agents (Vibe sessions, Epic workers) stop compiling the
same crates over and over. Written for a Ryzen 9 5900X (12 cores, 24
threads); adjust `jobs` for other CPUs.

Work in PowerShell. Show the user each change before making it, and don't
overwrite settings that are already there: merge into them.

## 1. Install sccache

```powershell
winget install --id Mozilla.sccache --exact --source winget --accept-package-agreements --accept-source-agreements
```

If winget can't find it (`winget search sccache` for the current id), use
`cargo install sccache --locked`. Open a new PowerShell so PATH updates,
then check `sccache --version`.

## 2. Put the cache on the Dev Drive, and make it big enough

The default cache is `%LOCALAPPDATA%\Mozilla\sccache` (on C:) and only
10 GB, which a few Bevy projects fill. Ask the user which drive letter is
the Dev Drive (`Get-Volume | Where-Object FileSystem -eq ReFS` lists the
candidates), then, with `X:` replaced:

```powershell
New-Item -ItemType Directory -Force X:\caches\sccache | Out-Null
[Environment]::SetEnvironmentVariable('SCCACHE_DIR', 'X:\caches\sccache', 'User')
[Environment]::SetEnvironmentVariable('SCCACHE_CACHE_SIZE', '50G', 'User')
sccache --stop-server   # the next build starts one with the new settings
```

These are user environment variables: Vibe (vibed) and anything else
already running only see them after a restart. Tell the user to quit and
reopen Vibe.

## 3. Tell Cargo to use it, with a job cap

Edit `%USERPROFILE%\.cargo\config.toml` (create it if missing). If it
already has a `[build]` table, add the keys to that one instead of making a
second table (TOML rejects duplicates):

```toml
[build]
rustc-wrapper = "sccache"
# 24 threads / 2-3 agents building at once. 6 if 4+ agents often build
# together; leave it out entirely if only one build ever runs at a time.
jobs = 10
```

Cargo reads this file on every build, so running agents pick it up on
their next `cargo` run.

## 4. Check it works

In any Rust project run `cargo build`, then `cargo clean; cargo build`
again, then:

```powershell
sccache --show-stats
```

"Compile requests" above zero means sccache is in the loop; the second
build should show cache hits. Some crates are never cached (your own
workspace crates, proc-macros, build scripts, dylibs like `bevy_dylib`),
so a hit rate well under 100% is normal.

If builds start failing with sccache errors, remove the `rustc-wrapper`
line and report the error to the user rather than working around it.

## 5. Check the Dev Drive clones (optional)

`scripts/check-cow-windows.ps1` from the vibe-ide repo checks that Vibe's
projects are on the Dev Drive and that session worktrees really share
blocks with the main checkout (no admin needed):

```powershell
powershell -ExecutionPolicy Bypass -File .\check-cow-windows.ps1
```

`[WARN]` lines about worktrees "on another drive" are sessions made before
a project moved to the Dev Drive; new sessions are fine.
