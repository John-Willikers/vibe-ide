//! `vibed` binary. The daemon runs on Linux and macOS only; see [`cli`].

#[cfg(unix)]
mod cli;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    // `vibed hook` runs on every agent tool call: skip clap, tokio and the
    // config entirely and get back to the agent in milliseconds.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("hook")) {
        vibe_hook::run_and_exit();
    }
    // The planner tool server (an MCP server on stdio) for Plan threads.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("plan-mcp")) {
        vibed::plan_mcp::run_and_exit();
    }
    // The plan tool server (an MCP server on stdio) for issue sessions.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("session-mcp")) {
        vibed::session_mcp::run_and_exit();
    }
    // The Claude chat view's permission prompt server (MCP on stdio).
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("permission-mcp")) {
        vibed::permission_mcp::run_and_exit();
    }
    cli::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("vibed: this platform is not supported (the daemon runs on Linux and macOS)");
    std::process::ExitCode::FAILURE
}
