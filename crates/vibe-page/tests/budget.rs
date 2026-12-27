//! Size budgets: the prompt cheat sheet stays small (it costs tokens on
//! every run) and the inlined CSS and JS stay reasonable.

use vibe_page::MODULES;
use vibe_page::modules::{ASSET_BUDGET, KIT_BUDGET};

#[test]
fn each_module_kit_md_fits_its_budget() {
    for m in MODULES {
        assert!(
            m.kit_md.len() <= m.kit_budget,
            "{}.kit.md is {} bytes, over its {} byte budget",
            m.name,
            m.kit_md.len(),
            m.kit_budget
        );
    }
}

#[test]
fn module_budgets_add_up_to_the_total() {
    let sum: usize = MODULES.iter().map(|m| m.kit_budget).sum();
    assert!(
        sum <= KIT_BUDGET,
        "module budgets add up to {sum}, over {KIT_BUDGET}"
    );
}

#[test]
fn assembled_kit_md_fits_the_total_budget() {
    let kit = vibe_page::kit_md();
    assert!(
        kit.len() <= KIT_BUDGET,
        "KIT.md is {} bytes, over {KIT_BUDGET}",
        kit.len()
    );
    // The rules around it stay short too.
    let prompt = vibe_page::prompt_instructions();
    assert!(
        prompt.len() - kit.len() <= 512,
        "{} bytes of rules",
        prompt.len() - kit.len()
    );
}

#[test]
fn css_and_js_fit_the_asset_budget() {
    let size = vibe_page::assembled_css().len() + vibe_page::assembled_js().len();
    assert!(
        size <= ASSET_BUDGET,
        "CSS + JS are {size} bytes, over {ASSET_BUDGET}"
    );
}
