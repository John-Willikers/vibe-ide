//! Prints a whole kit page to stdout.
//!
//! ```text
//! cargo run -p vibe-page --example kitchen-sink -- --dark  > page.html
//! cargo run -p vibe-page --example kitchen-sink -- --light > page.html
//! cargo run -p vibe-page --example kitchen-sink -- --light --markdown README.md > readme.html
//! cargo run -p vibe-page --example kitchen-sink -- --fragment answer.html > answer-page.html
//! ```
//!
//! With no input file it renders the kitchen sink: every module's showcase.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut theme = vibe_page::Theme::dark();
    let mut markdown = None;
    let mut fragment = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dark" => theme = vibe_page::Theme::dark(),
            "--light" => theme = vibe_page::Theme::light(),
            "--markdown" | "-m" => markdown = args.next(),
            "--fragment" | "-f" => fragment = args.next(),
            "--help" | "-h" => {
                println!(
                    "usage: kitchen-sink [--dark|--light] [--markdown FILE | --fragment FILE] > page.html"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument {other:?} (try --help)");
                return ExitCode::FAILURE;
            }
        }
    }
    let read =
        |path: &str| std::fs::read_to_string(path).map_err(|e| eprintln!("can't read {path}: {e}"));
    let body = match (markdown, fragment) {
        (Some(path), _) => match read(&path) {
            Ok(md) => vibe_page::from_markdown(&md),
            Err(()) => return ExitCode::FAILURE,
        },
        (None, Some(path)) => match read(&path) {
            Ok(raw) => vibe_page::extract_fragment(&raw).unwrap_or(raw),
            Err(()) => return ExitCode::FAILURE,
        },
        (None, None) => vibe_page::kitchen_sink(),
    };
    print!("{}", vibe_page::render(&body, &theme));
    ExitCode::SUCCESS
}
