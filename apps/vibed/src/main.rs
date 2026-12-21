//! `vibed` binary. The daemon runs on Linux and macOS only; see [`cli`].

#[cfg(unix)]
mod cli;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    cli::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("vibed: this platform is not supported (the daemon runs on Linux and macOS)");
    std::process::ExitCode::FAILURE
}
