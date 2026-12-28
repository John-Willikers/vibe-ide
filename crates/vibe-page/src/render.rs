//! Putting a page together: template, theme, every module's CSS and JS, and
//! the sanitized fragment.

use crate::modules::{MODULES, TEMPLATE};
use crate::sanitize::sanitize;
use crate::theme::Theme;

/// Renders a kit fragment as a whole, self-contained page.
///
/// The fragment is sanitized, then put into the template's
/// `<main class="v-page">`. Every module's CSS and JS goes inline under a
/// fresh CSP nonce, so nothing in the fragment itself can run.
pub fn render(fragment: &str, theme: &Theme) -> String {
    render_with_nonce(fragment, theme, &uuid::Uuid::new_v4().simple().to_string())
}

pub(crate) fn render_with_nonce(fragment: &str, theme: &Theme, nonce: &str) -> String {
    let content = sanitize(fragment);
    let mut styles = String::new();
    let mut scripts = String::new();
    for m in MODULES {
        if !m.css.trim().is_empty() {
            styles.push_str(&format!(
                "<style nonce=\"{nonce}\" data-module=\"{}\">\n{}\n</style>\n",
                m.name, m.css
            ));
        }
        if !m.js.trim().is_empty() {
            scripts.push_str(&format!(
                "<script nonce=\"{nonce}\" data-module=\"{}\">\n{}\n</script>\n",
                m.name, m.js
            ));
        }
    }
    let theme_css = theme.to_css();
    let scheme = if theme.dark { "dark" } else { "light" };
    fill(
        TEMPLATE,
        &[
            ("nonce", nonce),
            ("scheme", scheme),
            ("theme", &theme_css),
            ("styles", &styles),
            ("scripts", &scripts),
            ("content", &content),
        ],
    )
}

/// The kitchen-sink fragment: every module's showcase section, in registry
/// order. Render it to see the whole kit.
pub fn kitchen_sink() -> String {
    MODULES
        .iter()
        .map(|m| m.sink_html.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// All modules' CSS, in registry order.
pub fn assembled_css() -> String {
    MODULES.iter().map(|m| m.css).collect::<Vec<_>>().join("\n")
}

/// All modules' JS, in registry order.
pub fn assembled_js() -> String {
    MODULES
        .iter()
        .map(|m| m.js)
        .collect::<Vec<_>>()
        .join("\n;\n")
}

/// Replaces each `{{key}}` in one pass; inserted values are never scanned
/// again, so a fragment can't smuggle in a placeholder.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out =
        String::with_capacity(template.len() + values.iter().map(|(_, v)| v.len()).sum::<usize>());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}").and_then(|end| {
            let key = &after[..end];
            values
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v, end))
        }) {
            Some((value, end)) => {
                out.push_str(value);
                rest = &after[end + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_is_single_pass() {
        assert_eq!(
            fill("a {{x}} b {{y}} {{z}}", &[("x", "{{y}}"), ("y", "2")]),
            "a {{y}} b 2 {{z}}"
        );
    }

    #[test]
    fn page_has_csp_nonce_theme_and_content() {
        let page = render_with_nonce("<p>Hello</p>", &Theme::light(), "abc123");
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.contains("script-src 'nonce-abc123'"));
        assert!(page.contains("default-src 'none'"));
        assert!(page.contains("img-src data:"));
        assert!(page.contains(":root{color-scheme:light;"));
        assert!(page.contains("<main class=\"v-page\">\n<p>Hello</p>\n</main>"));
        assert!(!page.contains("{{"));
        // Every <style> and <script> carries the nonce.
        assert_eq!(
            page.matches("<style").count(),
            page.matches("<style nonce=\"abc123\"").count()
        );
        assert_eq!(
            page.matches("<script").count(),
            page.matches("<script nonce=\"abc123\"").count()
        );
    }

    #[test]
    fn nonces_differ_per_render() {
        let a = render("<p>x</p>", &Theme::dark());
        let b = render("<p>x</p>", &Theme::dark());
        assert_ne!(a, b);
    }

    #[test]
    fn fragment_scripts_never_reach_the_page() {
        let page = render_with_nonce(
            "<p onclick=\"alert(1)\">x</p><script>alert(2)</script><img src=x onerror=alert(3)>",
            &Theme::dark(),
            "n",
        );
        assert!(!page.contains("alert("));
    }

    #[test]
    fn module_assets_cannot_close_their_elements() {
        for m in MODULES {
            assert!(!m.css.contains("</style"), "{}", m.name);
            assert!(!m.js.contains("</script"), "{}", m.name);
        }
    }
}
