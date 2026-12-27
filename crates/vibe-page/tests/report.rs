//! The "done when" sample: a status-report fragment Claude could write from
//! the cheat sheet alone (hero, stats, a table, a timeline, callouts) stays
//! under 2 KB and renders into a whole page with all of it intact.

use vibe_page::{Theme, render, sanitize, text_preview};

const REPORT: &str = include_str!("fixtures/status-report.html");

#[test]
fn status_report_is_under_2_kb() {
    assert!(
        REPORT.len() < 2048,
        "status-report.html is {} bytes",
        REPORT.len()
    );
}

#[test]
fn status_report_survives_the_sanitizer_whole() {
    let clean = sanitize(REPORT);
    for piece in [
        r#"<v-hero title="Weekly ops report" eyebrow="Week 52">"#,
        r#"<v-badge tone="ok" pill="">"#,
        "<v-stats>",
        r#"<v-stat label="p95" value="182" unit="ms" delta="-8%" invert="" icon="clock" tone="info">"#,
        "<th data-delta=\"\">vs last week</th>",
        r#"<tr tone="warn">"#,
        "<v-timeline>",
        r#"<v-event when="Tue 09:20" title="Error spike" tone="bad" icon="alert">"#,
        r#"<v-callout tone="warn" title="Follow-up">"#,
    ] {
        assert!(clean.contains(piece), "{piece} missing from:\n{clean}");
    }
    // Nothing was renamed as an unknown tag.
    assert!(!clean.contains("data-v-tag"), "{clean}");
}

#[test]
fn status_report_renders_in_both_themes() {
    for theme in [Theme::dark(), Theme::light()] {
        let page = render(REPORT, &theme);
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(!page.contains("{{"));
        // Every module's script is on the page.
        for module in ["core", "components", "motion", "charts"] {
            let script = page
                .split("<script ")
                .skip(1)
                .any(|s| s.contains(&format!("data-module=\"{module}\"")));
            assert!(script, "{module} script missing");
        }
        let main = &page[page.find("<main class=\"v-page\">").unwrap()..];
        assert_eq!(main.matches("<v-event ").count(), 4);
        assert_eq!(main.matches("<v-stat ").count(), 4);
        assert_eq!(main.matches("<v-callout ").count(), 2);
    }
    let preview = text_preview(REPORT, 200);
    assert!(preview.contains("All systems green"), "{preview}");
}
