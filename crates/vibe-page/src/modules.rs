//! The module registry: the one list every part of the kit is built from.
//!
//! Each module lives in its own folder, `assets/<module>/`, holding
//! `<module>.css`, `<module>.js`, `<module>.kit.md` (its `KIT.md` lines) and
//! `<module>.sink.html` (its kitchen-sink section). [`render`](crate::render),
//! [`prompt_instructions`](crate::prompt_instructions), the sanitizer
//! allowlist, [`from_markdown`](crate::from_markdown) and the kitchen sink all
//! put the modules together in the order of [`MODULES`].
//!
//! Adding a module means adding its folder and one entry to [`MODULES`]
//! (plus `src/<module>.rs` and its `mod` line if it has a Rust side, such
//! as a Markdown hook). `components`, `motion` and `charts` already have
//! their `src/*.rs` stubs, so filling them only touches their own files and
//! their own entry here.

use pulldown_cmark::Event;

/// A Markdown hook: rewrites the `pulldown-cmark` event stream before it is
/// turned into HTML. Hooks run in registry order; each sees the output of
/// the ones before it.
pub type MarkdownHook = for<'a> fn(Vec<Event<'a>>) -> Vec<Event<'a>>;

/// One piece of the kit.
#[derive(Debug, Clone, Copy)]
pub struct Module {
    /// Folder and file stem under `assets/`.
    pub name: &'static str,
    /// Stylesheet, inlined in its own `<style>` element.
    pub css: &'static str,
    /// Script, inlined in its own `<script>` element (a syntax error in one
    /// module doesn't stop the others). It calls `Vibe.register(name, fn)`.
    pub js: &'static str,
    /// This module's `KIT.md` lines (the cheat sheet given to Claude).
    pub kit_md: &'static str,
    /// This module's kitchen-sink section.
    pub sink_html: &'static str,
    /// The `v-*` tags this module adds to the sanitizer allowlist.
    pub tags: &'static [&'static str],
    /// The attributes this module adds, per tag; `"*"` means on every tag.
    pub attributes: &'static [(&'static str, &'static [&'static str])],
    /// Byte budget for [`Module::kit_md`].
    pub kit_budget: usize,
    /// Markdown mappings this module adds to [`from_markdown`](crate::from_markdown).
    pub markdown: Option<MarkdownHook>,
}

impl Module {
    /// Whether this module allows `attr` on `tag` (or on every tag).
    pub fn allows_attribute(&self, tag: &str, attr: &str) -> bool {
        self.attributes
            .iter()
            .any(|(t, attrs)| (*t == tag || *t == "*") && attrs.contains(&attr))
    }
}

macro_rules! asset {
    ($module:literal, $ext:literal) => {
        include_str!(concat!("../assets/", $module, "/", $module, $ext))
    };
}

/// The base template every page is rendered into (part of the core module).
pub const TEMPLATE: &str = include_str!("../assets/core/template.html");

/// Budget for the whole assembled `KIT.md`, in bytes (about 1k prompt tokens).
pub const KIT_BUDGET: usize = 4096;

/// Budget for all CSS plus all JS, unminified, in bytes. The assets never
/// reach the prompt (only `KIT.md` does); this keeps a rendered page
/// reasonable with every component, the icon set and the charts inlined.
pub const ASSET_BUDGET: usize = 200 * 1024;

/// Every module, in assembly order. One entry per module.
pub const MODULES: &[Module] = &[
    Module {
        name: "core",
        css: asset!("core", ".css"),
        js: asset!("core", ".js"),
        kit_md: asset!("core", ".kit.md"),
        sink_html: asset!("core", ".sink.html"),
        tags: &["v-page", "v-callout"],
        attributes: &[
            ("*", &["tone"]),
            ("v-page", &["motion"]),
            ("v-callout", &["title"]),
            (
                "table",
                &[
                    "data-filter",
                    "data-compact",
                    "data-nosort",
                    "data-max-rows",
                ],
            ),
            ("th", &["data-delta"]),
        ],
        kit_budget: 1536,
        markdown: Some(crate::markdown::core_hook),
    },
    // #154 fills `components` and `motion` and may rebalance their shares
    // of its 2 KB.
    Module {
        name: "components",
        css: asset!("components", ".css"),
        js: asset!("components", ".js"),
        kit_md: asset!("components", ".kit.md"),
        sink_html: asset!("components", ".sink.html"),
        tags: crate::components::TAGS,
        attributes: crate::components::ATTRIBUTES,
        kit_budget: 1856,
        markdown: Some(crate::components::markdown),
    },
    Module {
        name: "motion",
        css: asset!("motion", ".css"),
        js: asset!("motion", ".js"),
        kit_md: asset!("motion", ".kit.md"),
        sink_html: asset!("motion", ".sink.html"),
        tags: &[],
        attributes: &[],
        kit_budget: 192,
        markdown: Some(crate::motion::markdown),
    },
    // #155: charts drawn from tables.
    Module {
        name: "charts",
        css: asset!("charts", ".css"),
        js: asset!("charts", ".js"),
        kit_md: asset!("charts", ".kit.md"),
        sink_html: asset!("charts", ".sink.html"),
        tags: &["v-chart", "v-spark"],
        attributes: &[
            ("v-chart", &["type", "title", "unit", "height"]),
            ("v-spark", &["values", "type"]),
            ("table", &["data-chart"]),
        ],
        kit_budget: 512,
        markdown: Some(crate::charts::markdown),
    },
];

/// The module with this name.
pub fn module(name: &str) -> Option<&'static Module> {
    MODULES.iter().find(|m| m.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_core_is_first() {
        assert_eq!(MODULES[0].name, "core");
        for (i, m) in MODULES.iter().enumerate() {
            assert!(
                MODULES[i + 1..].iter().all(|n| n.name != m.name),
                "{}",
                m.name
            );
        }
    }

    #[test]
    fn module_tags_are_v_tags() {
        for m in MODULES {
            for tag in m.tags {
                assert!(tag.starts_with("v-"), "{}: {tag}", m.name);
            }
        }
    }

    #[test]
    fn placeholder_modules_exist() {
        for name in ["components", "motion", "charts"] {
            assert!(module(name).is_some(), "{name}");
        }
    }
}
