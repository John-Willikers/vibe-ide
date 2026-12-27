//! Vibe page kit.
//!
//! Claude answers with a short HTML fragment (plain semantic HTML plus a few
//! `v-*` tags); the kit turns it into a polished, self-contained page. The
//! kit is split into modules (see [`modules`]); every piece of output is put
//! together from [`modules::MODULES`] in registry order.

pub mod markdown;
pub mod modules;
pub mod theme;

pub use modules::{MODULES, Module};
pub use theme::Theme;
