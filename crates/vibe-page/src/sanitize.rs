//! The sanitizer: an allowlist (ammonia) built from the base HTML set plus
//! every module's `v-*` tags and attributes.
//!
//! Dropped: `script` and `style` (with their content), `iframe`, `object`,
//! `embed`, `form`, `link`, `meta`, `base`, every `on*` attribute,
//! `javascript:` URLs, and any `src` that isn't a `data:` URI.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use crate::html::{Token, escape, tokenize};
use crate::modules::MODULES;

/// Standard tags every fragment may use.
pub const BASE_TAGS: &[&str] = &[
    // Text.
    "a",
    "abbr",
    "b",
    "bdi",
    "bdo",
    "br",
    "cite",
    "code",
    "data",
    "del",
    "dfn",
    "em",
    "i",
    "ins",
    "kbd",
    "mark",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "small",
    "span",
    "strong",
    "sub",
    "sup",
    "time",
    "u",
    "var",
    "wbr",
    // Blocks.
    "address",
    "article",
    "aside",
    "blockquote",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "li",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "ul",
    // Tables.
    "caption",
    "col",
    "colgroup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    // Media and widgets.
    "audio",
    "img",
    "picture",
    "source",
    "video",
    "progress",
    "meter",
    "input",
    // SVG basics.
    "svg",
    "g",
    "path",
    "circle",
    "ellipse",
    "rect",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "defs",
    "lineargradient",
    "linearGradient",
    "stop",
    "title",
    "desc",
];

/// Attributes allowed on every tag (plus `data-*` and `aria-*`).
pub const BASE_GENERIC_ATTRIBUTES: &[&str] =
    &["class", "id", "title", "style", "lang", "dir", "role"];

/// Attribute name prefixes allowed on every tag.
pub const BASE_ATTRIBUTE_PREFIXES: &[&str] = &["data-", "aria-"];

const SVG_ATTRIBUTES: &[&str] = &[
    "viewBox",
    "width",
    "height",
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-dasharray",
    "opacity",
    "transform",
    "x",
    "y",
    "x1",
    "y1",
    "x2",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "d",
    "points",
    "font-size",
    "font-weight",
    "text-anchor",
    "dominant-baseline",
    "xmlns",
    "offset",
    "stop-color",
    "stop-opacity",
    "gradientUnits",
    "preserveAspectRatio",
];

/// Attributes allowed on specific standard tags.
pub const BASE_TAG_ATTRIBUTES: &[(&str, &[&str])] = &[
    ("a", &["href"]),
    ("img", &["src", "alt", "width", "height", "loading"]),
    ("audio", &["src", "controls", "loop", "muted"]),
    (
        "video",
        &[
            "src",
            "controls",
            "loop",
            "muted",
            "poster",
            "width",
            "height",
            "playsinline",
        ],
    ),
    ("source", &["src", "type", "media"]),
    ("td", &["colspan", "rowspan", "headers"]),
    ("th", &["colspan", "rowspan", "headers", "scope", "abbr"]),
    ("col", &["span"]),
    ("colgroup", &["span"]),
    ("ol", &["start", "reversed", "type"]),
    ("li", &["value"]),
    ("time", &["datetime"]),
    ("data", &["value"]),
    ("del", &["datetime"]),
    ("ins", &["datetime"]),
    ("details", &["open"]),
    ("progress", &["value", "max"]),
    ("meter", &["value", "min", "max", "low", "high", "optimum"]),
    ("input", &["checked"]),
    ("svg", SVG_ATTRIBUTES),
    ("g", SVG_ATTRIBUTES),
    ("path", SVG_ATTRIBUTES),
    ("circle", SVG_ATTRIBUTES),
    ("ellipse", SVG_ATTRIBUTES),
    ("rect", SVG_ATTRIBUTES),
    ("line", SVG_ATTRIBUTES),
    ("polyline", SVG_ATTRIBUTES),
    ("polygon", SVG_ATTRIBUTES),
    ("text", SVG_ATTRIBUTES),
    ("tspan", SVG_ATTRIBUTES),
    ("lineargradient", SVG_ATTRIBUTES),
    ("linearGradient", SVG_ATTRIBUTES),
    ("stop", SVG_ATTRIBUTES),
];

/// Attributes the sanitizer forces, whatever the fragment said: the only
/// input is a disabled checkbox.
pub const FORCED_ATTRIBUTES: &[(&str, &str, &str)] =
    &[("input", "type", "checkbox"), ("input", "disabled", "")];

/// Tags dropped together with their content.
const CLEAN_CONTENT_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "template", "noscript", "textarea", "select",
    "xmp", "noembed", "noframes", "head",
];

/// Whether the sanitizer keeps `attr` on `tag` (ignoring its value).
pub fn is_allowed_attribute(tag: &str, attr: &str) -> bool {
    BASE_GENERIC_ATTRIBUTES.contains(&attr)
        || BASE_ATTRIBUTE_PREFIXES.iter().any(|p| attr.starts_with(p))
        || BASE_TAG_ATTRIBUTES
            .iter()
            .any(|(t, attrs)| *t == tag && attrs.contains(&attr))
        || FORCED_ATTRIBUTES
            .iter()
            .any(|(t, a, _)| *t == tag && *a == attr)
        || MODULES.iter().any(|m| m.allows_attribute(tag, attr))
}

/// Whether the sanitizer keeps `tag`.
pub fn is_allowed_tag(tag: &str) -> bool {
    BASE_TAGS.contains(&tag) || MODULES.iter().any(|m| m.tags.contains(&tag))
}

fn cleaner() -> &'static ammonia::Builder<'static> {
    static CLEANER: OnceLock<ammonia::Builder<'static>> = OnceLock::new();
    CLEANER.get_or_init(|| {
        let mut tags: HashSet<&'static str> = BASE_TAGS.iter().copied().collect();
        let mut generic: HashSet<&'static str> = BASE_GENERIC_ATTRIBUTES.iter().copied().collect();
        let mut per_tag: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
        for (tag, attrs) in BASE_TAG_ATTRIBUTES {
            per_tag
                .entry(tag)
                .or_default()
                .extend(attrs.iter().copied());
        }
        for m in MODULES {
            tags.extend(m.tags.iter().copied());
            for (tag, attrs) in m.attributes {
                if *tag == "*" {
                    generic.extend(attrs.iter().copied());
                } else {
                    per_tag
                        .entry(tag)
                        .or_default()
                        .extend(attrs.iter().copied());
                }
            }
        }
        let mut b = ammonia::Builder::empty();
        b.tags(tags)
            .clean_content_tags(CLEAN_CONTENT_TAGS.iter().copied().collect())
            .generic_attributes(generic)
            .generic_attribute_prefixes(BASE_ATTRIBUTE_PREFIXES.iter().copied().collect())
            .tag_attributes(per_tag)
            .url_schemes(["http", "https", "mailto", "data"].into_iter().collect())
            .url_relative(ammonia::UrlRelative::PassThrough)
            .link_rel(Some("noopener noreferrer"))
            .strip_comments(true)
            .attribute_filter(filter_attribute);
        for (tag, attr, value) in FORCED_ATTRIBUTES {
            b.set_tag_attribute_value(*tag, *attr, *value);
        }
        b
    })
}

/// `src` must be a `data:` image, audio or video; `href` can't be `data:`.
fn filter_attribute<'u>(_element: &str, attribute: &str, value: &'u str) -> Option<Cow<'u, str>> {
    let v = url_for_scheme_check(value);
    match attribute {
        "src" | "poster" => ["data:image/", "data:audio/", "data:video/"]
            .iter()
            .any(|p| v.starts_with(p))
            .then_some(Cow::Borrowed(value)),
        "href" => (!v.starts_with("data:")).then_some(Cow::Borrowed(value)),
        _ => Some(Cow::Borrowed(value)),
    }
}

/// A URL the way the URL parser (and browsers) read its scheme: leading and
/// trailing C0 controls and spaces stripped, every tab, newline and carriage
/// return removed anywhere, lower-cased. So `da&#9;ta:`, `&#1;data:` and
/// `data&#x0A;:` all read as `data:`.
fn url_for_scheme_check(value: &str) -> String {
    value
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Cleans a fragment down to the allowlist. Unknown `v-*` tags become
/// `<span data-v-tag="name">` (shown as a plain block) so their children
/// survive in place.
pub fn sanitize(fragment: &str) -> String {
    cleaner()
        .clean(&rename_unknown_v_tags(fragment))
        .to_string()
}

fn rename_unknown_v_tags(src: &str) -> Cow<'_, str> {
    if !src.contains("<v-") && !src.contains("<V-") {
        return Cow::Borrowed(src);
    }
    let mut out = String::with_capacity(src.len() + 32);
    for token in tokenize(src) {
        match &token {
            Token::Start {
                name,
                attrs,
                self_closing,
                ..
            } if name.starts_with("v-") && !is_allowed_tag(name) => {
                out.push_str("<span data-v-tag=\"");
                out.push_str(&escape(name));
                out.push('"');
                for (k, v) in attrs.iter().filter(|(k, _)| k != "data-v-tag") {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    out.push_str(&v.replace('"', "&quot;"));
                    out.push('"');
                }
                out.push_str(if *self_closing { "></span>" } else { ">" });
            }
            Token::End { name, .. } if name.starts_with("v-") && !is_allowed_tag(name) => {
                out.push_str("</span>");
            }
            _ => out.push_str(token.raw()),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_tags_and_attributes_are_allowed() {
        assert!(is_allowed_tag("v-callout"));
        assert!(is_allowed_attribute("td", "tone"));
        assert!(is_allowed_attribute("table", "data-filter"));
        assert!(!is_allowed_attribute("p", "onclick"));
        assert!(!is_allowed_tag("script"));
    }

    #[test]
    fn unknown_v_tags_keep_their_children() {
        let out = sanitize("<v-wobble wobble=\"lg\" tone=\"ok\"><p>hi</p></v-wobble>");
        assert_eq!(
            out,
            "<span data-v-tag=\"v-wobble\" tone=\"ok\"><p>hi</p></span>"
        );
    }
}
