//! Keeps every module honest: what its `.kit.md` tells Claude must be
//! allowed by the sanitizer, shown in its kitchen sink and implemented in
//! its CSS or JS, and everything the module allows must be in its `.kit.md`.

use crate::html::{Token, tokenize};
use crate::modules::{MODULES, Module};
use crate::sanitize::{is_allowed_attribute, sanitize};

/// Every `(tag, attribute)` pair on the start tags of `src`, plus bare
/// tags as `(tag, "")`.
fn uses(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for token in tokenize(src) {
        if let Token::Start { name, attrs, .. } = token {
            out.push((name.clone(), String::new()));
            for (attr, _) in attrs {
                out.push((name.clone(), attr));
            }
        }
    }
    out
}

fn has_tag(uses: &[(String, String)], tag: &str) -> bool {
    uses.iter().any(|(t, _)| t == tag)
}

/// `attr` on `tag`, or on any tag when `tag` is `"*"`.
fn has_attr(uses: &[(String, String)], tag: &str, attr: &str) -> bool {
    uses.iter()
        .any(|(t, a)| a == attr && (tag == "*" || t == tag))
}

fn implemented(m: &Module, name: &str) -> bool {
    m.css.contains(name) || m.js.contains(name)
}

fn check(m: &Module) -> Vec<String> {
    let mut problems = Vec::new();
    let kit = uses(m.kit_md);
    let sink = uses(m.sink_html);
    let clean_sink = uses(&sanitize(m.sink_html));
    let name = m.name;

    // Forward: what the cheat sheet names.
    for (tag, attr) in &kit {
        if attr.is_empty() {
            if tag.starts_with("v-") && !m.tags.contains(&tag.as_str()) {
                problems.push(format!(
                    "{name}.kit.md names <{tag}>, not in the module's tags"
                ));
            }
            continue;
        }
        if !is_allowed_attribute(tag, attr) {
            problems.push(format!(
                "{name}.kit.md names {attr} on <{tag}>, which the sanitizer drops"
            ));
        } else if m.allows_attribute(tag, attr)
            && !(has_attr(&sink, tag, attr) || has_attr(&sink, "*", attr))
        {
            problems.push(format!(
                "{name}.kit.md names {attr} on <{tag}>, missing from {name}.sink.html"
            ));
        }
    }

    // Reverse: what the module allows.
    for tag in m.tags {
        if !has_tag(&kit, tag) {
            problems.push(format!("<{tag}> is missing from {name}.kit.md"));
        }
        if !has_tag(&sink, tag) {
            problems.push(format!("<{tag}> is missing from {name}.sink.html"));
        }
        if !has_tag(&clean_sink, tag) {
            problems.push(format!("<{tag}> doesn't survive the sanitizer"));
        }
        if !implemented(m, tag) {
            problems.push(format!("<{tag}> is in neither {name}.css nor {name}.js"));
        }
    }
    for (tag, attrs) in m.attributes {
        for attr in *attrs {
            let on = if *tag == "*" {
                "any tag".to_string()
            } else {
                format!("<{tag}>")
            };
            if !has_attr(&kit, tag, attr) {
                problems.push(format!("{attr} on {on} is missing from {name}.kit.md"));
            }
            if !has_attr(&sink, tag, attr) {
                problems.push(format!("{attr} on {on} is missing from {name}.sink.html"));
            }
            if !has_attr(&clean_sink, tag, attr) {
                problems.push(format!("{attr} on {on} doesn't survive the sanitizer"));
            }
            if !implemented(m, attr) {
                problems.push(format!(
                    "{attr} on {on} is in neither {name}.css nor {name}.js"
                ));
            }
        }
    }
    problems
}

#[test]
fn every_module_is_consistent() {
    let problems: Vec<String> = MODULES.iter().flat_map(check).collect();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn the_check_catches_drift() {
    // A module whose cheat sheet, sink and code disagree.
    let bad = Module {
        name: "bad",
        css: "v-known{}",
        js: "",
        kit_md: "- <v-known size=\"lg\">x</v-known> <v-ghost>y</v-ghost> <p onclick=\"x\">z</p>",
        sink_html: "<v-known>x</v-known>",
        tags: &["v-known", "v-unused"],
        attributes: &[("v-known", &["size"])],
        kit_budget: 100,
        markdown: None,
    };
    let problems = check(&bad).join("\n");
    for want in [
        "names <v-ghost>",
        "names onclick on <p>",
        "<v-unused> is missing from bad.kit.md",
        "<v-unused> is in neither",
        "size on <v-known> is missing from bad.sink.html",
        "size on <v-known> is in neither",
    ] {
        assert!(problems.contains(want), "{want} not in:\n{problems}");
    }
}
