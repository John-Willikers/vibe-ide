//! What Claude is told: the short answer rules plus the assembled `KIT.md`.

use crate::modules::MODULES;

/// Every module's `KIT.md` lines, in registry order.
pub fn kit_md() -> String {
    MODULES
        .iter()
        .map(|m| m.kit_md.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// The system-prompt text for a run whose answer should be a kit page
/// (the daemon passes it to `--append-system-prompt`).
pub fn prompt_instructions() -> String {
    format!(
        "Your final answer is shown as a rendered web page built with the Vibe page kit below. \
         Write the answer itself as a kit fragment and nothing else: no greeting or sign-off \
         around it, no code fence.\n\n{}",
        kit_md()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_carry_the_kit() {
        let p = prompt_instructions();
        assert!(p.contains("kit fragment"));
        assert!(p.ends_with(&kit_md()));
        assert!(kit_md().starts_with("# Vibe page kit"));
    }
}
