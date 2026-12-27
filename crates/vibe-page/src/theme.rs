//! The theme tokens a page is drawn with, set as CSS variables (`--v-*`).

/// Colours, shape and fonts of a page. Every field is a CSS value; the GUI
/// maps its own theme onto these, and [`Theme::dark`] / [`Theme::light`]
/// are the defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Page background.
    pub bg: String,
    /// Raised surfaces: table headers, cards, code blocks.
    pub surface: String,
    /// A second, stronger surface: zebra rows, hovers, inline code.
    pub surface_2: String,
    pub border: String,
    /// Body text.
    pub fg: String,
    /// Secondary text.
    pub muted: String,
    pub accent: String,
    pub info: String,
    pub ok: String,
    pub warn: String,
    pub bad: String,
    /// Whether this is a dark theme (sets `color-scheme`, so form controls
    /// and scrollbars match).
    pub dark: bool,
    /// Corner radius (`--v-radius`).
    pub radius: String,
    /// Body font stack (`--v-font`).
    pub font: String,
    /// Monospace font stack (`--v-mono`).
    pub mono: String,
}

const FONT: &str = "system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", \"Noto Sans\", \"Liberation Sans\", Arial, sans-serif";
const MONO: &str = "ui-monospace, SFMono-Regular, \"SF Mono\", Menlo, Consolas, \"Cascadia Mono\", \"Liberation Mono\", monospace";

impl Theme {
    /// The default dark theme.
    pub fn dark() -> Self {
        Theme {
            bg: "#0f1116".into(),
            surface: "#171a21".into(),
            surface_2: "#1f232c".into(),
            border: "#2b303b".into(),
            fg: "#e6e8ee".into(),
            muted: "#98a1b0".into(),
            accent: "#8b93ff".into(),
            info: "#4ea8ff".into(),
            ok: "#3ec486".into(),
            warn: "#e8a83a".into(),
            bad: "#f26464".into(),
            dark: true,
            radius: "10px".into(),
            font: FONT.into(),
            mono: MONO.into(),
        }
    }

    /// The default light theme.
    pub fn light() -> Self {
        Theme {
            bg: "#fbfbfd".into(),
            surface: "#ffffff".into(),
            surface_2: "#f2f4f7".into(),
            border: "#e2e5eb".into(),
            fg: "#1b1f27".into(),
            muted: "#5c6576".into(),
            accent: "#4f56d6".into(),
            info: "#1a6fe0".into(),
            ok: "#178a55".into(),
            warn: "#b4730f".into(),
            bad: "#cf3338".into(),
            dark: false,
            radius: "10px".into(),
            font: FONT.into(),
            mono: MONO.into(),
        }
    }

    /// The CSS variables as `(name, value)` pairs, in a fixed order.
    pub fn variables(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("--v-bg", self.bg.as_str()),
            ("--v-surface", self.surface.as_str()),
            ("--v-surface-2", self.surface_2.as_str()),
            ("--v-border", self.border.as_str()),
            ("--v-fg", self.fg.as_str()),
            ("--v-muted", self.muted.as_str()),
            ("--v-accent", self.accent.as_str()),
            ("--v-info", self.info.as_str()),
            ("--v-ok", self.ok.as_str()),
            ("--v-warn", self.warn.as_str()),
            ("--v-bad", self.bad.as_str()),
            ("--v-radius", self.radius.as_str()),
            ("--v-font", self.font.as_str()),
            ("--v-mono", self.mono.as_str()),
        ]
    }

    /// The `:root{…}` block that sets the variables. Values are cleaned so a
    /// theme can't break out of the block (no `;`, braces or `<`).
    pub fn to_css(&self) -> String {
        let mut css = String::from(":root{color-scheme:");
        css.push_str(if self.dark { "dark" } else { "light" });
        for (name, value) in self.variables() {
            css.push(';');
            css.push_str(name);
            css.push(':');
            css.push_str(&clean_value(value));
        }
        css.push('}');
        css
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::dark()
    }
}

/// Drops the characters that could end a declaration, the block or the
/// `<style>` element.
fn clean_value(value: &str) -> String {
    let v: String = value
        .chars()
        .filter(|c| !matches!(c, ';' | '{' | '}' | '<' | '>' | '\\') && !c.is_control())
        .collect();
    let v = v.trim();
    if v.is_empty() {
        "initial".into()
    } else {
        v.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_sets_every_variable_and_the_scheme() {
        let css = Theme::dark().to_css();
        assert!(css.starts_with(":root{color-scheme:dark;"));
        assert!(css.ends_with('}'));
        for (name, _) in Theme::dark().variables() {
            assert!(css.contains(&format!("{name}:")), "{name}");
        }
        assert!(css.contains("--v-accent:#8b93ff"));
        assert!(Theme::light().to_css().contains("color-scheme:light"));
    }

    #[test]
    fn values_cannot_escape_the_block() {
        let theme = Theme {
            accent: "red;}</style><script>alert(1)</script>".into(),
            bg: "  ".into(),
            ..Theme::light()
        };
        let css = theme.to_css();
        assert_eq!(css.matches('}').count(), 1);
        assert!(!css.contains('<'));
        assert!(css.contains("--v-bg:initial"));
    }

    #[test]
    fn defaults_differ() {
        assert_ne!(Theme::dark(), Theme::light());
        assert!(Theme::dark().dark && !Theme::light().dark);
    }
}
