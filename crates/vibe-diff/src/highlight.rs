//! Tree-sitter syntax highlighting mapped to stable per-line style ids.
//!
//! Highlighting never fails: an unknown language, a query that does not
//! compile, or a parse error mid-file all degrade to "no spans".

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};
use vibe_proto::Span;

use crate::text::split_lines;

/// Syntax spans of one line, byte offsets relative to the line start
/// (line terminator excluded). Sorted, non-overlapping.
pub type LineSpans = Vec<Span>;

/// Stable syntax style ids carried in [`Span::style`].
///
/// The table is append-only: ids are part of the wire protocol. `0` means
/// "plain" and is never emitted for a syntax span (only emphasis spans use
/// it). Tree-sitter capture names are matched by their most specific
/// recognized prefix, so `@function.method.call` maps to
/// [`FUNCTION_METHOD`](style::FUNCTION_METHOD) and `@keyword.return` to
/// [`KEYWORD`](style::KEYWORD). Plain `@variable` captures are deliberately
/// not recognized (they would be painted in the default color anyway).
///
/// | id | name |
/// |----|------|
/// | 0 | plain (no syntax style) |
/// | 1 | attribute |
/// | 2 | boolean |
/// | 3 | comment |
/// | 4 | comment.documentation |
/// | 5 | constant |
/// | 6 | constant.builtin |
/// | 7 | constructor |
/// | 8 | embedded |
/// | 9 | escape |
/// | 10 | function |
/// | 11 | function.builtin |
/// | 12 | function.macro |
/// | 13 | function.method |
/// | 14 | keyword |
/// | 15 | label |
/// | 16 | module |
/// | 17 | namespace |
/// | 18 | number |
/// | 19 | operator |
/// | 20 | property |
/// | 21 | punctuation |
/// | 22 | punctuation.bracket |
/// | 23 | punctuation.delimiter |
/// | 24 | punctuation.special |
/// | 25 | string |
/// | 26 | string.special |
/// | 27 | tag |
/// | 28 | type |
/// | 29 | type.builtin |
/// | 30 | variable.builtin |
/// | 31 | variable.parameter |
pub mod style {
    pub const PLAIN: u16 = 0;
    pub const ATTRIBUTE: u16 = 1;
    pub const BOOLEAN: u16 = 2;
    pub const COMMENT: u16 = 3;
    pub const COMMENT_DOCUMENTATION: u16 = 4;
    pub const CONSTANT: u16 = 5;
    pub const CONSTANT_BUILTIN: u16 = 6;
    pub const CONSTRUCTOR: u16 = 7;
    pub const EMBEDDED: u16 = 8;
    pub const ESCAPE: u16 = 9;
    pub const FUNCTION: u16 = 10;
    pub const FUNCTION_BUILTIN: u16 = 11;
    pub const FUNCTION_MACRO: u16 = 12;
    pub const FUNCTION_METHOD: u16 = 13;
    pub const KEYWORD: u16 = 14;
    pub const LABEL: u16 = 15;
    pub const MODULE: u16 = 16;
    pub const NAMESPACE: u16 = 17;
    pub const NUMBER: u16 = 18;
    pub const OPERATOR: u16 = 19;
    pub const PROPERTY: u16 = 20;
    pub const PUNCTUATION: u16 = 21;
    pub const PUNCTUATION_BRACKET: u16 = 22;
    pub const PUNCTUATION_DELIMITER: u16 = 23;
    pub const PUNCTUATION_SPECIAL: u16 = 24;
    pub const STRING: u16 = 25;
    pub const STRING_SPECIAL: u16 = 26;
    pub const TAG: u16 = 27;
    pub const TYPE: u16 = 28;
    pub const TYPE_BUILTIN: u16 = 29;
    pub const VARIABLE_BUILTIN: u16 = 30;
    pub const VARIABLE_PARAMETER: u16 = 31;

    /// Capture names by id (`NAMES[id]`); index 0 is `"plain"`.
    pub const NAMES: &[&str] = &[
        "plain",
        "attribute",
        "boolean",
        "comment",
        "comment.documentation",
        "constant",
        "constant.builtin",
        "constructor",
        "embedded",
        "escape",
        "function",
        "function.builtin",
        "function.macro",
        "function.method",
        "keyword",
        "label",
        "module",
        "namespace",
        "number",
        "operator",
        "property",
        "punctuation",
        "punctuation.bracket",
        "punctuation.delimiter",
        "punctuation.special",
        "string",
        "string.special",
        "tag",
        "type",
        "type.builtin",
        "variable.builtin",
        "variable.parameter",
    ];

    /// Name of a style id, `None` if out of range.
    pub fn name(id: u16) -> Option<&'static str> {
        NAMES.get(id as usize).copied()
    }
}

/// Languages with a bundled tree-sitter grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Json,
    Toml,
    Go,
    Bash,
    Css,
    Html,
    Yaml,
}

const LANGUAGE_COUNT: usize = 12;

impl Language {
    pub const ALL: [Language; LANGUAGE_COUNT] = [
        Language::Rust,
        Language::JavaScript,
        Language::TypeScript,
        Language::Tsx,
        Language::Python,
        Language::Json,
        Language::Toml,
        Language::Go,
        Language::Bash,
        Language::Css,
        Language::Html,
        Language::Yaml,
    ];

    /// Guess the language from a file name / extension. `None` = unknown.
    pub fn from_path(path: impl AsRef<Path>) -> Option<Language> {
        let path = path.as_ref();
        let name = path.file_name()?.to_str()?;
        let by_name = match name {
            "Cargo.lock" | "Pipfile" | "poetry.lock" | "uv.lock" => Some(Language::Toml),
            ".bashrc" | ".bash_profile" | ".bash_aliases" | ".profile" | ".zshrc" | ".zprofile"
            | ".envrc" | "PKGBUILD" => Some(Language::Bash),
            _ => None,
        };
        if by_name.is_some() {
            return by_name;
        }
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Language::Rust,
            "js" | "mjs" | "cjs" | "jsx" => Language::JavaScript,
            "ts" | "mts" | "cts" => Language::TypeScript,
            "tsx" => Language::Tsx,
            "py" | "pyi" | "pyw" => Language::Python,
            "json" | "jsonc" | "json5" | "geojson" => Language::Json,
            "toml" => Language::Toml,
            "go" => Language::Go,
            "sh" | "bash" | "zsh" | "ksh" => Language::Bash,
            "css" => Language::Css,
            "html" | "htm" | "xhtml" => Language::Html,
            "yaml" | "yml" => Language::Yaml,
            _ => return None,
        })
    }

    /// Map an injection name (e.g. from `<script>` in HTML) to a language.
    fn from_injection_name(name: &str) -> Option<Language> {
        Some(match name {
            "rust" => Language::Rust,
            "javascript" | "js" => Language::JavaScript,
            "typescript" | "ts" => Language::TypeScript,
            "tsx" => Language::Tsx,
            "python" | "py" => Language::Python,
            "json" => Language::Json,
            "toml" => Language::Toml,
            "go" => Language::Go,
            "bash" | "sh" | "shell" => Language::Bash,
            "css" => Language::Css,
            "html" => Language::Html,
            "yaml" | "yml" => Language::Yaml,
            _ => return None,
        })
    }

    fn index(self) -> usize {
        self as usize
    }

    fn build_config(self) -> Option<HighlightConfiguration> {
        use tree_sitter_javascript as js;
        use tree_sitter_typescript as ts;
        let cat = |a: &str, b: &str| format!("{a}\n{b}");
        let (lang, name, highlights, injections, locals): (
            tree_sitter::Language,
            &str,
            String,
            &str,
            String,
        ) = match self {
            Language::Rust => (
                tree_sitter_rust::LANGUAGE.into(),
                "rust",
                tree_sitter_rust::HIGHLIGHTS_QUERY.into(),
                tree_sitter_rust::INJECTIONS_QUERY,
                String::new(),
            ),
            Language::JavaScript => (
                js::LANGUAGE.into(),
                "javascript",
                cat(js::HIGHLIGHT_QUERY, js::JSX_HIGHLIGHT_QUERY),
                js::INJECTIONS_QUERY,
                js::LOCALS_QUERY.into(),
            ),
            Language::TypeScript => (
                ts::LANGUAGE_TYPESCRIPT.into(),
                "typescript",
                cat(ts::HIGHLIGHTS_QUERY, js::HIGHLIGHT_QUERY),
                js::INJECTIONS_QUERY,
                cat(ts::LOCALS_QUERY, js::LOCALS_QUERY),
            ),
            Language::Tsx => (
                ts::LANGUAGE_TSX.into(),
                "tsx",
                format!(
                    "{}\n{}\n{}",
                    ts::HIGHLIGHTS_QUERY,
                    js::HIGHLIGHT_QUERY,
                    js::JSX_HIGHLIGHT_QUERY
                ),
                js::INJECTIONS_QUERY,
                cat(ts::LOCALS_QUERY, js::LOCALS_QUERY),
            ),
            Language::Python => (
                tree_sitter_python::LANGUAGE.into(),
                "python",
                tree_sitter_python::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Json => (
                tree_sitter_json::LANGUAGE.into(),
                "json",
                tree_sitter_json::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Toml => (
                tree_sitter_toml_ng::LANGUAGE.into(),
                "toml",
                tree_sitter_toml_ng::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Go => (
                tree_sitter_go::LANGUAGE.into(),
                "go",
                tree_sitter_go::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Bash => (
                tree_sitter_bash::LANGUAGE.into(),
                "bash",
                tree_sitter_bash::HIGHLIGHT_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Css => (
                tree_sitter_css::LANGUAGE.into(),
                "css",
                tree_sitter_css::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
            Language::Html => (
                tree_sitter_html::LANGUAGE.into(),
                "html",
                tree_sitter_html::HIGHLIGHTS_QUERY.into(),
                tree_sitter_html::INJECTIONS_QUERY,
                String::new(),
            ),
            Language::Yaml => (
                tree_sitter_yaml::LANGUAGE.into(),
                "yaml",
                tree_sitter_yaml::HIGHLIGHTS_QUERY.into(),
                "",
                String::new(),
            ),
        };
        let mut config =
            HighlightConfiguration::new(lang, name, &highlights, injections, &locals).ok()?;
        // Index 0 ("plain") must never match a capture, so configure with
        // the real names only and shift by one when reading highlights.
        config.configure(&style::NAMES[1..]);
        Some(config)
    }

    /// The cached highlight configuration, `None` if it failed to build.
    pub(crate) fn config(self) -> Option<&'static HighlightConfiguration> {
        static CONFIGS: [OnceLock<Option<HighlightConfiguration>>; LANGUAGE_COUNT] =
            [const { OnceLock::new() }; LANGUAGE_COUNT];
        CONFIGS[self.index()]
            .get_or_init(|| self.build_config())
            .as_ref()
    }
}

/// Time budget for highlighting one file (one side of a diff).
pub const HIGHLIGHT_TIMEOUT: Duration = Duration::from_millis(500);

/// Highlight a whole file. Returns one [`LineSpans`] per line, using the
/// same line split as the diff (`\n`-terminated; `\r\n` excluded from the
/// span range). Any failure — no grammar, a panic in the highlighter, or
/// running past [`HIGHLIGHT_TIMEOUT`] — yields empty spans for every line.
pub fn highlight(lang: Language, source: &str) -> Vec<LineSpans> {
    highlight_with_timeout(lang, source, HIGHLIGHT_TIMEOUT)
}

/// [`highlight`] with an explicit time budget. A watchdog thread raises
/// tree-sitter's cancellation flag when the budget runs out, which stops
/// both parsing and query iteration.
pub fn highlight_with_timeout(lang: Language, source: &str, timeout: Duration) -> Vec<LineSpans> {
    let lines = split_lines(source);
    let mut out: Vec<LineSpans> = vec![Vec::new(); lines.len()];
    if lines.is_empty() {
        return out;
    }
    let cancel = AtomicUsize::new(0);
    let complete = std::thread::scope(|scope| {
        let (done, done_rx) = channel::<()>();
        let flag = &cancel;
        // If the watchdog cannot be spawned, highlight without a timeout.
        let _ = std::thread::Builder::new()
            .name("vibe-diff-hl-watchdog".into())
            .spawn_scoped(scope, move || {
                if let Err(RecvTimeoutError::Timeout) = done_rx.recv_timeout(timeout) {
                    flag.store(1, Ordering::SeqCst);
                }
            });
        let result = catch_unwind(AssertUnwindSafe(|| {
            highlight_into(lang, source, &lines, &mut out, &cancel)
        }));
        drop(done);
        matches!(result, Ok(Some(())))
    });
    if !complete {
        out.iter_mut().for_each(Vec::clear);
    }
    out
}

/// `highlight` for an optional language: unknown → empty spans per line.
pub fn highlight_opt(lang: Option<Language>, source: &str) -> Vec<LineSpans> {
    match lang {
        Some(lang) => highlight(lang, source),
        None => vec![Vec::new(); split_lines(source).len()],
    }
}

fn highlight_into(
    lang: Language,
    source: &str,
    lines: &[crate::text::LineRange],
    out: &mut [LineSpans],
    cancel: &AtomicUsize,
) -> Option<()> {
    let config = lang.config()?;
    let mut highlighter = Highlighter::new();
    let events = highlighter
        .highlight(config, source.as_bytes(), None, Some(cancel), |name| {
            Language::from_injection_name(name).and_then(Language::config)
        })
        .ok()?;
    let mut stack: Vec<u16> = Vec::new();
    for event in events {
        match event.ok()? {
            HighlightEvent::HighlightStart(h) => stack.push(h.0 as u16 + 1),
            HighlightEvent::HighlightEnd => {
                stack.pop();
            }
            HighlightEvent::Source { start, end } => {
                if let Some(&style) = stack.last() {
                    push_range(lines, out, start, end, style);
                }
            }
        }
    }
    Some(())
}

/// Add `[start, end)` (file byte offsets) with `style` to every line it touches.
fn push_range(
    lines: &[crate::text::LineRange],
    out: &mut [LineSpans],
    start: usize,
    end: usize,
    style: u16,
) {
    let mut i = lines.partition_point(|l| l.end_full <= start);
    while i < lines.len() && lines[i].start < end {
        let l = &lines[i];
        let s = start.max(l.start);
        let e = end.min(l.end);
        if s < e {
            let s = (s - l.start) as u32;
            let e = (e - l.start) as u32;
            let spans = &mut out[i];
            match spans.last_mut() {
                Some(last) if last.style == style && last.end == s => last.end = e,
                _ => spans.push(Span {
                    start: s,
                    end: e,
                    style,
                    emphasis: false,
                }),
            }
        }
        i += 1;
    }
}
