//! `vibed` binary; see [`cli`].

mod cli;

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
    // What a Run terminal runs: the launch steps, then `docker run`.
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(vibed::run_launch::SUBCOMMAND))
    {
        return match std::env::args_os().nth(2) {
            Some(file) => vibed::run_launch::run(std::path::Path::new(&file)),
            None => {
                eprintln!("usage: vibed run-launch <file>");
                std::process::ExitCode::FAILURE
            }
        };
    }
    // The Claude chat view's permission prompt server (MCP on stdio).
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("permission-mcp")) {
        vibed::permission_mcp::run_and_exit();
    }
    cli::main()
}
