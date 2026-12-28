//! `from_markdown` snapshots: each `tests/snapshots/<name>.md` must turn
//! into `<name>.html`. Run with `UPDATE_SNAPSHOTS=1` to rewrite them after
//! an intended change (then review the diff).

use std::path::PathBuf;

use vibe_page::from_markdown;

fn snapshot(name: &str) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots");
    let md = std::fs::read_to_string(dir.join(format!("{name}.md"))).unwrap();
    let got = from_markdown(&md);
    let path = dir.join(format!("{name}.html"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing {}: run with UPDATE_SNAPSHOTS=1", path.display()));
    assert_eq!(got, want, "{name}.md");
}

#[test]
fn basics() {
    snapshot("basics");
}

#[test]
fn table() {
    snapshot("table");
}

#[test]
fn alerts() {
    snapshot("alerts");
}

#[test]
fn tasks() {
    snapshot("tasks");
}

#[test]
fn footnotes() {
    snapshot("footnotes");
}

#[test]
fn raw_html() {
    snapshot("raw-html");
}

/// The components hooks: leading `h1` + paragraph as a hero, fenced
/// `diff` as `v-diff`, fenced `console`/`shell-session` as `v-terminal`.
#[test]
fn components() {
    snapshot("components");
}

#[test]
fn hero_needs_a_paragraph() {
    snapshot("hero-without-paragraph");
}

#[test]
fn only_a_leading_h1_becomes_a_hero() {
    let html = from_markdown("Intro.\n\n# Later heading\n\nText.\n");
    assert!(!html.contains("v-hero"), "{html}");
}

/// Weekly numbers (dates, then week labels) become line charts that open
/// on the table.
#[test]
fn chart_weekly() {
    snapshot("chart-weekly");
}

/// Categories with currency and percent columns become a bar chart.
#[test]
fn chart_bar() {
    snapshot("chart-bar");
}

/// Tables that aren't clearly charts stay plain tables.
#[test]
fn chart_unclear() {
    snapshot("chart-unclear");
}
