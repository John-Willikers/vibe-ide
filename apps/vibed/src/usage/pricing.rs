//! API prices: what the tokens in a transcript would cost at the
//! Anthropic API's list prices, in $ per million tokens (MTok).
//!
//! A model id is priced by the longest matching prefix in the table
//! ([`Pricing::price`]), so dated ids (`claude-haiku-4-5-20251001`) and
//! point releases share their family's price. `[usage.prices.<prefix>]`
//! overrides in `config.toml` are tried before the built-in table. Cache
//! prices default to multiples of the input price (see
//! [`ModelPrice`]).

use std::collections::BTreeMap;

use vibe_config::config::ModelPrice;
use vibe_proto::TokenCounts;

/// The built-in `(prefix, input $/MTok, output $/MTok)`, as of 2026-12-21.
const BUILTIN: &[(&str, f64, f64)] = &[
    ("claude-opus-5-5", 4.0, 20.0),
    ("claude-opus-5", 5.0, 25.0),
    ("claude-opus-4", 5.0, 25.0),
    ("claude-sonnet-5", 2.0, 10.0),
    ("claude-sonnet-4", 3.0, 15.0),
    ("claude-haiku-4-5", 1.0, 5.0),
    ("claude-fable-5", 10.0, 50.0),
];

/// Claude Code's model aliases, and the ids they stand for today.
const ALIASES: &[(&str, &str)] = &[
    ("opus", "claude-opus-5-5"),
    ("sonnet", "claude-sonnet-5"),
    ("haiku", "claude-haiku-4-5"),
];

/// The price table. See the module docs.
#[derive(Debug, Clone)]
pub(crate) struct Pricing {
    /// Overrides (longest prefix first), then the built-ins (likewise).
    table: Vec<(String, ModelPrice)>,
}

impl Pricing {
    /// The built-in table under `overrides` (`[usage.prices]`).
    pub fn new(overrides: &BTreeMap<String, ModelPrice>) -> Self {
        let mut ours: Vec<_> = overrides.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let mut builtin: Vec<_> = BUILTIN
            .iter()
            .map(|(k, i, o)| (k.to_string(), ModelPrice::new(*i, *o)))
            .collect();
        for t in [&mut ours, &mut builtin] {
            t.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        }
        ours.extend(builtin);
        Self { table: ours }
    }

    /// The id a transcript's model is priced and grouped under:
    /// `claude-opus-5-5[1m]` → `claude-opus-5-5` (the 1M-context variant
    /// costs the same), and the aliases `opus`/`sonnet`/`haiku` → the
    /// current ids.
    pub fn normalize(model: &str) -> String {
        let base = match model.find('[') {
            Some(i) => &model[..i],
            None => model,
        }
        .trim();
        ALIASES
            .iter()
            .find(|(alias, _)| *alias == base)
            .map_or(base, |(_, id)| id)
            .to_string()
    }

    /// The price of `model` (normalized first): the first entry that is
    /// the whole id or a prefix of it ending at a `-`, so `claude-opus-5`
    /// doesn't price `claude-opus-50`.
    pub fn price(&self, model: &str) -> Option<&ModelPrice> {
        let model = Self::normalize(model);
        self.table
            .iter()
            .find(|(prefix, _)| {
                model
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
            })
            .map(|(_, p)| p)
    }

    /// The cost of `t` on `model` in µ$; `None` if the model has no price.
    /// Tokens × $/MTok is µ$ (a million tokens at $1 is 1,000,000 µ$);
    /// each kind is rounded separately.
    pub fn cost_micros(&self, model: &str, t: &TokenCounts) -> Option<u64> {
        let p = self.price(model)?;
        let micros = |tokens: u64, price: f64| (tokens as f64 * price).round() as u64;
        Some(
            [
                micros(t.input, p.input),
                micros(t.output, p.output),
                micros(t.cache_read, p.cache_read()),
                micros(t.cache_write_5m, p.cache_write_5m()),
                micros(t.cache_write_1h, p.cache_write_1h()),
            ]
            .into_iter()
            .fold(0, u64::saturating_add),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin() -> Pricing {
        Pricing::new(&BTreeMap::new())
    }

    #[test]
    fn normalize_strips_context_suffix_and_resolves_aliases() {
        assert_eq!(Pricing::normalize("claude-opus-5-5[1m]"), "claude-opus-5-5");
        assert_eq!(Pricing::normalize("sonnet"), "claude-sonnet-5");
        assert_eq!(Pricing::normalize("opus"), "claude-opus-5-5");
        assert_eq!(Pricing::normalize("haiku"), "claude-haiku-4-5");
        assert_eq!(
            Pricing::normalize("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5-20251001"
        );
    }

    #[test]
    fn longest_prefix_wins() {
        let p = builtin();
        assert_eq!(p.price("claude-opus-5-5").unwrap().input, 4.0);
        assert_eq!(p.price("claude-opus-5-5[1m]").unwrap().input, 4.0);
        assert_eq!(p.price("claude-opus-5").unwrap().input, 5.0);
        assert_eq!(p.price("claude-opus-5-1").unwrap().input, 5.0);
        assert_eq!(p.price("claude-haiku-4-5-20251001").unwrap().output, 5.0);
        assert_eq!(p.price("sonnet").unwrap().input, 2.0);
        // A prefix only matches up to a `-`.
        assert!(p.price("claude-opus-50").is_none());
    }

    #[test]
    fn overrides_win_over_builtins() {
        let mut o = BTreeMap::new();
        o.insert("claude-opus-5-5".to_string(), ModelPrice::new(3.0, 15.0));
        // Even a shorter override beats a longer built-in.
        o.insert("claude-sonnet".to_string(), ModelPrice::new(9.0, 9.0));
        let p = Pricing::new(&o);
        assert_eq!(p.price("claude-opus-5-5").unwrap().input, 3.0);
        assert_eq!(p.price("claude-opus-5").unwrap().input, 5.0);
        assert_eq!(p.price("claude-sonnet-5").unwrap().input, 9.0);
    }

    #[test]
    fn cost_of_a_real_message() {
        let t = TokenCounts {
            input: 10,
            output: 1725,
            cache_read: 213_443,
            cache_write_5m: 0,
            cache_write_1h: 51_170,
        };
        // 10×4 + 1725×20 + 213443×0.4 + 51170×8.
        assert_eq!(
            builtin().cost_micros("claude-opus-5-5", &t),
            Some(40 + 34_500 + 85_377 + 409_360)
        );
        let five = TokenCounts {
            cache_write_5m: 1000,
            ..Default::default()
        };
        // 1.25 × $4.
        assert_eq!(builtin().cost_micros("opus", &five), Some(5000));
    }

    #[test]
    fn explicit_cache_prices_win() {
        let mut o = BTreeMap::new();
        o.insert(
            "m".to_string(),
            ModelPrice {
                cache_read: Some(1.0),
                cache_write_5m: Some(2.0),
                cache_write_1h: Some(3.0),
                ..ModelPrice::new(100.0, 100.0)
            },
        );
        let t = TokenCounts {
            cache_read: 1,
            cache_write_5m: 1,
            cache_write_1h: 1,
            ..Default::default()
        };
        assert_eq!(Pricing::new(&o).cost_micros("m", &t), Some(6));
    }

    #[test]
    fn unknown_models_are_unpriced() {
        assert_eq!(
            builtin().cost_micros("mystery", &TokenCounts::default()),
            None
        );
    }
}
