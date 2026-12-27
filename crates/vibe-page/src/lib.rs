//! Vibe page kit.
//!
//! Claude answers with a short HTML fragment (plain semantic HTML plus a few
//! `v-*` tags); the kit turns it into a polished, self-contained page. The
//! kit is split into modules (see [`modules`]); every piece of output is put
//! together from [`modules::MODULES`] in registry order.

pub mod charts;
pub mod components;
#[cfg(test)]
mod consistency;
mod extract;
mod html;
pub mod markdown;
pub mod modules;
pub mod motion;
mod prompt;
mod render;
pub mod sanitize;
pub mod theme;

pub use extract::{extract_fragment, text_preview};
pub use markdown::from_markdown;
pub use modules::{MODULES, Module};
pub use prompt::{kit_md, prompt_instructions};
pub use render::{assembled_css, assembled_js, kitchen_sink, render};
pub use sanitize::sanitize;
pub use theme::Theme;
