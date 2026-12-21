//! Settings → Keyboard shortcuts: every command with its binding. Click a
//! binding and press keys to change it (Escape cancels); reset to the
//! default or unbind per command. Conflicts are flagged on both sides.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, FontWeight, Keystroke, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::Input,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::SettingsView;
use crate::app_settings;
use crate::logic::fuzzy;
use crate::logic::keymap::{self, Capture, Chord, Command, Os, Scope};

/// A gpui keystroke as a chord.
pub fn chord_of(ks: &Keystroke) -> Chord {
    Chord {
        ctrl: ks.modifiers.control,
        alt: ks.modifiers.alt,
        shift: ks.modifiers.shift,
        cmd: ks.modifiers.platform,
        key: ks.key.to_lowercase(),
    }
}

impl SettingsView {
    /// Record the next keystroke as `cmd`'s binding.
    pub(super) fn start_capture(&mut self, cmd: Command, cx: &mut Context<Self>) {
        self.capturing = Some(cmd);
        self.capture_error = None;
        let weak = cx.entity().downgrade();
        // Interceptors run before key bindings: the keys being recorded
        // don't also trigger their current command.
        self.capture_sub = Some(cx.intercept_keystrokes(move |ev, _window, cx| {
            let ks = ev.keystroke.clone();
            let handled = weak
                .update(cx, |this, cx| this.on_capture_key(&ks, cx))
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        }));
        cx.notify();
    }

    pub(super) fn stop_capture(&mut self, cx: &mut Context<Self>) {
        if self.capturing.take().is_some() {
            self.capture_sub = None;
            self.capture_error = None;
            cx.notify();
        }
    }

    /// A key while recording; true when consumed.
    fn on_capture_key(&mut self, ks: &Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(cmd) = self.capturing else {
            return false;
        };
        match keymap::capture(chord_of(ks), Os::current()) {
            Capture::Ignore => false,
            Capture::Cancel => {
                self.stop_capture(cx);
                true
            }
            Capture::Reject(e) => {
                self.capture_error = Some(e.into());
                cx.notify();
                true
            }
            Capture::Accept(chord) => {
                app_settings::change(cx, |s| {
                    keymap::set_override(&mut s.keybindings, cmd, Some(&chord), Os::current())
                });
                self.stop_capture(cx);
                true
            }
        }
    }

    fn set_binding(cmd: Command, chord: Option<Chord>, cx: &mut App) {
        app_settings::change(cx, |s| {
            keymap::set_override(&mut s.keybindings, cmd, chord.as_ref(), Os::current())
        });
    }

    pub(super) fn render_keybindings(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let os = Os::current();
        let overrides = app_settings::get(cx).keybindings.clone();
        let eff = keymap::by_category(&keymap::effective(os, &overrides));
        let conflicts = keymap::conflicts(&eff);
        let reserved: Vec<String> = keymap::terminal_reserved(&eff)
            .iter()
            .map(|(_, k)| k.display(os))
            .collect();
        let lost: Vec<String> = keymap::terminal_lost(&eff)
            .iter()
            .map(|(_, k)| k.display(os))
            .collect();
        let query = self.key_filter.read(cx).value().to_string();
        let theme = cx.theme();

        let mut rows = v_flex()
            .mt_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden();
        let mut last_cat = "";
        let mut shown = 0;
        for (ix, (cmd, chord)) in eff.iter().enumerate() {
            let hay = format!(
                "{} {} {}",
                cmd.category(),
                cmd.label(),
                chord.as_ref().map(|c| c.display(os)).unwrap_or_default()
            );
            if fuzzy::fuzzy_match(&query, &hay).is_none() {
                continue;
            }
            if cmd.category() != last_cat {
                last_cat = cmd.category();
                rows = rows.child(
                    div()
                        .px_3()
                        .py_1p5()
                        .when(shown > 0, |el| el.border_t_1().border_color(theme.border))
                        .bg(theme.secondary.opacity(0.6))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(cmd.category().to_uppercase()),
                );
            }
            shown += 1;
            let cmd = *cmd;
            let capturing = self.capturing == Some(cmd);
            let overridden = overrides.contains_key(cmd.id());
            let clash: Vec<&str> = conflicts
                .get(&cmd)
                .map(|v| v.iter().map(|c| c.label()).collect())
                .unwrap_or_default();
            let scope_tag = match cmd.scope() {
                Scope::Global => Some(("works in the terminal", theme.primary)),
                Scope::Chat => Some(("chat composer", theme.muted_foreground)),
                Scope::Editor => Some(("file editor", theme.muted_foreground)),
                Scope::App => None,
            };
            let chip_text: SharedString = if capturing {
                "Press keys…  (Esc cancels)".into()
            } else {
                chord
                    .as_ref()
                    .map_or("Not bound".into(), |c| c.display(os).into())
            };
            let warn_color = theme.danger;
            let chip = h_flex()
                .id(("key-chip", ix))
                .h(px(26.))
                .min_w(px(96.))
                .px_2p5()
                .justify_center()
                .rounded_md()
                .border_1()
                .cursor_pointer()
                .text_xs()
                .font_family(crate::workspace::mono())
                .when(capturing, |el| {
                    el.border_color(theme.primary)
                        .bg(theme.primary.opacity(0.12))
                        .text_color(theme.primary)
                })
                .when(!capturing && chord.is_some(), |el| {
                    el.border_color(if clash.is_empty() {
                        theme.border
                    } else {
                        warn_color
                    })
                    .bg(theme.secondary)
                    .text_color(theme.foreground)
                    .hover(|st| st.border_color(theme.primary))
                })
                .when(!capturing && chord.is_none(), |el| {
                    el.border_dashed()
                        .border_color(theme.border)
                        .text_color(theme.muted_foreground)
                        .hover(|st| st.border_color(theme.primary))
                })
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new("Click, then press the new shortcut")
                        .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.capturing == Some(cmd) {
                        this.stop_capture(cx);
                    } else {
                        this.start_capture(cmd, cx);
                    }
                }))
                .child(chip_text);
            let terminal_note = chord
                .as_ref()
                .filter(|c| cmd.scope() == Scope::Global && c.is_terminal_key())
                .map(|c| format!("{} won't reach terminal programs", c.display(os)));
            rows = rows.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .when(capturing, |el| el.bg(theme.primary.opacity(0.05)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().child(cmd.label()))
                                    .when_some(scope_tag, |el, (t, color)| {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .rounded_sm()
                                                .border_1()
                                                .border_color(color.opacity(0.4))
                                                .text_color(color)
                                                .text_xs()
                                                .child(t),
                                        )
                                    }),
                            )
                            .when(!clash.is_empty(), |el| {
                                el.child(
                                    h_flex()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(warn_color)
                                        .child(Icon::new(IconName::TriangleAlert).xsmall())
                                        .child(format!("Also bound to: {}", clash.join(", "))),
                                )
                            })
                            .when(capturing && self.capture_error.is_some(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(warn_color)
                                        .children(self.capture_error.clone()),
                                )
                            })
                            .when_some(terminal_note.filter(|_| !capturing), |el, n| {
                                el.child(
                                    div().text_xs().text_color(theme.muted_foreground).child(n),
                                )
                            }),
                    )
                    .child(chip)
                    .child(
                        h_flex()
                            .w(px(60.))
                            .gap_0p5()
                            .justify_end()
                            .when(overridden, |el| {
                                el.child(
                                    Button::new(("key-reset", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(Lucide::RotateCcw)
                                        .tooltip(match cmd.default_chord(os) {
                                            Some(d) => format!("Reset to {}", d.display(os)),
                                            None => "Reset (not bound by default)".into(),
                                        })
                                        .on_click(move |_, _, cx| {
                                            Self::set_binding(cmd, cmd.default_chord(os), cx)
                                        }),
                                )
                            })
                            .when(chord.is_some(), |el| {
                                el.child(
                                    Button::new(("key-unbind", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .tooltip("Remove this shortcut")
                                        .on_click(move |_, _, cx| Self::set_binding(cmd, None, cx)),
                                )
                            }),
                    ),
            );
        }
        if shown == 0 {
            rows = rows.child(
                div()
                    .px_3()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No command matches."),
            );
        }
        let mut reserved_text = if reserved.is_empty() {
            "A focused terminal sends every key to its program.".to_string()
        } else {
            format!(
                "A focused terminal sends every key to its program (Ctrl+P, Ctrl+R, Alt+B…); \
                 only these app shortcuts work there too: {}.",
                reserved.join(" · ")
            )
        };
        if !lost.is_empty() {
            reserved_text.push_str(&format!(
                " Terminal programs lose {}: unbind or change it to give it back.",
                lost.join(", ")
            ));
        }
        let any_override = !overrides.is_empty();
        v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.key_filter).small()))
                    .child(
                        Button::new("keys-reset-all")
                            .outline()
                            .small()
                            .icon(Lucide::RotateCcw)
                            .label("Reset all")
                            .disabled(!any_override)
                            .on_click(|_, _, cx| {
                                app_settings::change(cx, |s| s.keybindings.clear())
                            }),
                    ),
            )
            .child(
                h_flex()
                    .mt_3()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .bg(theme.info.opacity(0.10))
                    .border_1()
                    .border_color(theme.info.opacity(0.35))
                    .text_xs()
                    .child(
                        Icon::new(Lucide::SquareTerminal)
                            .xsmall()
                            .text_color(theme.info),
                    )
                    .child(div().flex_1().min_w_0().child(reserved_text)),
            )
            .child(rows)
            .into_any_element()
    }
}
