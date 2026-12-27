//! `extract_fragment` and `text_preview`.

use vibe_page::{extract_fragment, text_preview};

#[test]
fn bare_fragment_is_kept_as_is() {
    let src = "<h1>Report</h1>\n<p>All good.</p>";
    assert_eq!(extract_fragment(src).as_deref(), Some(src));
    assert_eq!(
        extract_fragment("\n\n  <p>x</p>  \n").as_deref(),
        Some("<p>x</p>")
    );
}

#[test]
fn html_fence_is_unwrapped() {
    let src = "Here is the page:\n\n```html\n<h1>Report</h1>\n<p>Done.</p>\n```\n\nAnything else?";
    assert_eq!(
        extract_fragment(src).as_deref(),
        Some("<h1>Report</h1>\n<p>Done.</p>")
    );
    let upper = "```HTML\n<p>x</p>\n```";
    assert_eq!(extract_fragment(upper).as_deref(), Some("<p>x</p>"));
    let tilde = "~~~html\n<p>x</p>\n~~~";
    assert_eq!(extract_fragment(tilde).as_deref(), Some("<p>x</p>"));
}

#[test]
fn untagged_fence_with_markup_is_unwrapped() {
    let src = "```\n<table><tr><td>1</td></tr></table>\n```";
    assert_eq!(
        extract_fragment(src).as_deref(),
        Some("<table><tr><td>1</td></tr></table>")
    );
}

#[test]
fn unterminated_fence_runs_to_the_end() {
    let src = "```html\n<p>cut off</p>\n";
    assert_eq!(extract_fragment(src).as_deref(), Some("<p>cut off</p>"));
}

#[test]
fn whole_document_gives_its_body() {
    let src = "<!DOCTYPE html>\n<html><head><title>T</title><style>p{}</style></head>\n<body class=\"x\">\n<h2>Hi</h2>\n<p>there</p>\n</body></html>";
    assert_eq!(
        extract_fragment(src).as_deref(),
        Some("<h2>Hi</h2>\n<p>there</p>")
    );
    let no_body = "<html><head><title>T</title></head><p>only</p></html>";
    assert_eq!(extract_fragment(no_body).as_deref(), Some("<p>only</p>"));
    let fenced_doc = "```html\n<html><body><p>in fence</p></body></html>\n```";
    assert_eq!(
        extract_fragment(fenced_doc).as_deref(),
        Some("<p>in fence</p>")
    );
}

#[test]
fn chatter_before_and_after_is_dropped() {
    let src = "Sure! Here's the summary you asked for.\n\n<h1>Summary</h1>\n<v-callout tone=\"ok\" title=\"Healthy\">No action needed.</v-callout>\n\nLet me know if you want more detail.";
    assert_eq!(
        extract_fragment(src).as_deref(),
        Some(
            "<h1>Summary</h1>\n<v-callout tone=\"ok\" title=\"Healthy\">No action needed.</v-callout>"
        )
    );
}

#[test]
fn plain_text_and_markdown_are_not_html() {
    assert_eq!(extract_fragment(""), None);
    assert_eq!(extract_fragment("   \n "), None);
    assert_eq!(extract_fragment("All done, nothing to report."), None);
    assert_eq!(extract_fragment("if a < b and b > c then"), None);
    assert_eq!(
        extract_fragment("# Title\n\nPress <kbd>Ctrl</kbd> to copy, and **that's** it."),
        None
    );
    assert_eq!(extract_fragment("```rust\nfn main() {}\n```"), None);
}

#[test]
fn preview_of_nested_markup() {
    let src = "<h1>Deploy <em>report</em></h1><p>All <strong>3 <em>services</em></strong> are&nbsp;up &amp; healthy.</p><script>alert(1)</script><ul><li>one</li><li>two <code>x</code><ul><li>deep</li></ul></li></ul>";
    assert_eq!(
        text_preview(src, 500),
        "Deploy report\nAll 3 services are up & healthy.\n• one\n• two x\n• deep"
    );
}

#[test]
fn preview_of_tables() {
    let src = "<table data-filter><thead><tr><th>Service</th><th> p95 </th><th>Change</th></tr></thead>\n<tbody>\n<tr><td>api</td><td>120 ms</td><td>-4.1%</td></tr>\n<tr><td>web</td><td></td><td>+2%</td></tr></tbody><tfoot><tr><td>Total</td><td>2</td><td></td></tr></tfoot></table>";
    assert_eq!(
        text_preview(src, 500),
        "Service · p95 · Change\napi · 120 ms · -4.1%\nweb · · +2%\nTotal · 2 ·"
    );
}

#[test]
fn preview_of_callouts_checklists_and_svg() {
    let src = r#"<v-callout tone="warn" title="Heads up">Back <b>up</b> first.</v-callout><ul><li><input type="checkbox" checked disabled> Ship</li><li><input type="checkbox" disabled> Test</li></ul><svg viewBox="0 0 1 1"><text>noise</text></svg><v-unknown>kept</v-unknown>"#;
    assert_eq!(
        text_preview(src, 500),
        "Heads up: Back up first.\n☑ Ship\n☐ Test\nkept"
    );
}

#[test]
fn preview_is_cut_at_a_word() {
    let src = "<p>The quick brown fox jumps over the lazy dog again and again.</p>";
    let out = text_preview(src, 30);
    assert!(out.chars().count() <= 30, "{out}");
    assert!(out.ends_with('…'), "{out}");
    assert_eq!(out, "The quick brown fox jumps…");
    assert_eq!(text_preview("<p>short</p>", 30), "short");
}
