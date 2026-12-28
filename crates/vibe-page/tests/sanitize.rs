//! The sanitizer drops everything that could run or reach the network, and
//! keeps the kit's own vocabulary.

use vibe_page::sanitize;

#[test]
fn scripts_are_dropped_with_their_content() {
    let out = sanitize("<p>a</p><script>alert(1)</script><SCRIPT src=x></SCRIPT><p>b</p>");
    assert_eq!(out, "<p>a</p><p>b</p>");
}

#[test]
fn event_handlers_are_dropped() {
    let out = sanitize(
        r#"<p onclick="alert(1)" OnMouseOver="x()">hi</p><img src="data:image/png;base64,AA==" onerror="alert(2)"><v-callout onload="x()">c</v-callout>"#,
    );
    assert!(!out.to_lowercase().contains("on"), "{out}");
    assert!(out.contains("<p>hi</p>"));
    assert!(out.contains("<v-callout>c</v-callout>"));
}

#[test]
fn javascript_urls_are_dropped() {
    for src in [
        r#"<a href="javascript:alert(1)">x</a>"#,
        r#"<a href=" JaVaScRiPt:alert(1)">x</a>"#,
        r#"<a href="jav&#x09;ascript:alert(1)">x</a>"#,
        r#"<a href="data:text/html,<script>alert(1)</script>">x</a>"#,
        r#"<a href="vbscript:x">x</a>"#,
        r#"<a href="da&#9;ta:text/html,<script>alert(1)</script>">x</a>"#,
        r#"<a href="&#1;data:text/html,<script>alert(1)</script>">x</a>"#,
        r#"<a href="data&#x0A;:text/html,<script>alert(1)</script>">x</a>"#,
    ] {
        let out = sanitize(src);
        assert!(!out.contains("href"), "{src} -> {out}");
        assert!(out.contains(">x</a>"), "{src} -> {out}");
    }
    let ok = sanitize(r##"<a href="https://example.com">x</a><a href="#top">t</a>"##);
    assert!(ok.contains(r#"href="https://example.com""#), "{ok}");
    assert!(ok.contains(r##"href="#top""##), "{ok}");
}

#[test]
fn style_tags_are_dropped_but_style_attributes_kept() {
    let out = sanitize(r#"<style>body{display:none}</style><p style="color:red">x</p>"#);
    assert_eq!(out, r#"<p style="color:red">x</p>"#);
}

#[test]
fn frames_embeds_forms_and_head_tags_are_dropped() {
    let out = sanitize(
        r#"<iframe src="https://evil"></iframe><object data="x">o</object><embed src="x"><form action="https://evil"><p>in form</p></form><link rel="stylesheet" href="x"><meta http-equiv="refresh" content="0"><base href="https://evil/">"#,
    );
    for bad in [
        "<iframe", "<object", "<embed", "<form", "<link", "<meta", "<base", "evil", ">o<",
    ] {
        assert!(!out.contains(bad), "{bad} in {out}");
    }
    assert!(out.contains("<p>in form</p>"));
}

#[test]
fn obfuscated_srcs_are_read_like_a_browser() {
    let out = sanitize(
        r#"<img src="&#1; da&#9;ta:image/png;base64,AA==" alt="ok"><img src="ht&#10;tps://tracker/x.png" alt="no">"#,
    );
    assert!(out.contains("base64,AA=="), "{out}");
    assert!(!out.contains("tracker"), "{out}");
}

#[test]
fn images_only_from_data_uris() {
    let out = sanitize(
        r#"<img src="https://tracker/pixel.png" alt="a"><img src="data:image/svg+xml;base64,PHN2Zy8+" alt="b">"#,
    );
    assert!(!out.contains("tracker"), "{out}");
    assert!(
        out.contains(r#"src="data:image/svg+xml;base64,PHN2Zy8+""#),
        "{out}"
    );
}

#[test]
fn v_tags_and_data_attributes_are_kept() {
    let src = r#"<v-callout tone="warn" title="Heads up">Back up first.</v-callout><table data-filter data-max-rows="5" data-anything="x"><thead><tr><th data-delta tone="ok">Δ</th></tr></thead><tbody><tr tone="bad"><td tone="ok">+1%</td></tr></tbody></table><v-page motion="none"><p>x</p></v-page>"#;
    let out = sanitize(src);
    for keep in [
        r#"<v-callout tone="warn" title="Heads up">"#,
        r#"data-filter="""#,
        r#"data-max-rows="5""#,
        r#"data-anything="x""#,
        r#"<th data-delta="" tone="ok">"#,
        r#"<tr tone="bad">"#,
        r#"<v-page motion="none">"#,
    ] {
        assert!(out.contains(keep), "{keep} missing from {out}");
    }
}

#[test]
fn checkboxes_are_forced_disabled() {
    let out = sanitize(r#"<ul><li><input type="text" checked name="x"> Done</li></ul>"#);
    assert!(out.contains("checked"), "{out}");
    assert!(out.contains(r#"type="checkbox""#), "{out}");
    assert!(out.contains("disabled"), "{out}");
    assert!(!out.contains("name="), "{out}");
}

#[test]
fn svg_basics_survive_with_camel_case_attributes() {
    let out = sanitize(
        r#"<svg viewBox="0 0 10 10" width="10"><path d="M0 0L10 10" stroke="red"/><script>alert(1)</script><foreignObject><p>x</p></foreignObject></svg>"#,
    );
    assert!(out.contains(r#"viewBox="0 0 10 10""#), "{out}");
    assert!(
        out.contains(r#"<path d="M0 0L10 10" stroke="red">"#),
        "{out}"
    );
    assert!(!out.contains("alert"), "{out}");
    assert!(!out.contains("foreignObject"), "{out}");
}

#[test]
fn external_links_get_noopener() {
    let out = sanitize(r#"<a href="https://example.com" target="_blank">x</a>"#);
    assert!(out.contains(r#"rel="noopener noreferrer""#), "{out}");
    assert!(!out.contains("target"), "{out}");
}

#[test]
fn component_links_only_keep_safe_urls() {
    for tag in ["v-card", "v-button"] {
        for href in [
            "javascript:alert(1)",
            " JaVaScRiPt:alert(1)",
            "jav&#x09;ascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:x",
        ] {
            let out = sanitize(&format!(r#"<{tag} href="{href}">x</{tag}>"#));
            assert!(!out.contains("href"), "{tag} {href} -> {out}");
            assert!(out.contains(&format!("<{tag}>x</{tag}>")), "{out}");
        }
        let ok = sanitize(&format!(r#"<{tag} href="https://example.com">x</{tag}>"#));
        assert!(ok.contains(r#"href="https://example.com""#), "{ok}");
    }
}

#[test]
fn component_vocabulary_survives() {
    let src = r#"<v-hero title="T" eyebrow="E" tone="ok" size="lg">s</v-hero><v-stats><v-stat label="L" value="1" unit="ms" delta="-2%" invert icon="clock"></v-stat></v-stats><v-checklist><li done>a</li></v-checklist><v-filter for="g"></v-filter><v-grid cols="3" id="g"><v-card data-tag="x">c</v-card></v-grid><pre data-lines data-highlight="1-2"><code class="language-rust">x</code></pre>"#;
    let out = sanitize(src);
    for keep in [
        r#"eyebrow="E""#,
        r#"size="lg""#,
        r#"delta="-2%""#,
        "invert",
        r#"<li done="">"#,
        r#"for="g""#,
        r#"cols="3""#,
        r#"data-tag="x""#,
        r#"data-highlight="1-2""#,
        r#"class="language-rust""#,
    ] {
        assert!(out.contains(keep), "{keep} missing from {out}");
    }
    // Component attributes stay on the tags that take them.
    let out = sanitize(r#"<p eyebrow="x" cols="2" for="y">p</p>"#);
    assert_eq!(out, "<p>p</p>");
}
