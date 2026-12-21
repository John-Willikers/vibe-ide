# GPUI 0.3 + gpui-component 1.0 + alacritty_terminal 0.26: feasibility spike

Run on 2026-12-20, about 18:40 America/Chicago. Host: Ubuntu 20.04, glibc 2.31, Rust 1.100.1, 12 cores, headless Xvfb, Mesa 21.2.6 llvmpipe/lavapipe (software Vulkan 1.1).

Spike crate: `gpui-spike/` with two binaries.
- `src/main.rs`: the IDE shell (Tree sidebar, two TabBar rows, gpui-component `Editor`, dark theme).
- `src/bin/term.rs`: the terminal (portable-pty bash → alacritty `Term` → gpui `canvas`).
- `shot.sh <bin> <out.png> [secs]`: starts Xvfb `:142` without Composite, runs the binary, takes a screenshot.

## Results

| # | Goal | Result | Evidence |
|---|------|--------|----------|
| 1 | Window with a Tree sidebar, a Session TabBar, a file TabBar and a body, dark theme | **PASS** | `shot_shell.png`; after clicking: `shot_shell_clicked.png` |
| 2 | Renders under Xvfb on llvmpipe | **PASS, with 2 workarounds (see below)** | Same screenshots, plus the release build `shot_shell_release.png` |
| 3 | Terminal: bash, then `ls --color=always /`, colored grid | **PASS** | `shot_term.png`; keyboard input through xdotool: `shot_term_typed.png` |
| 4 | Build times, binary size, API notes | Done | Below |

Bonus checks that also passed:
- Mouse clicks switch tabs and select tree rows.
- xdotool typing reaches the gpui-component `Editor` (`shot_shell_editor_typed.png`) and the terminal's `on_key_down` handler.

## Renderer on Linux: what failed and how it was fixed

GPUI 0.3 on Linux renders through **wgpu 31** (crate `gpui_renderer_wgpu`). It does not use blade. The instance is created with `Backends::VULKAN | Backends::GL` and gpui tries every adapter in turn.

There is **no env var that makes it work** on this box. These were tried and did nothing: `WGPU_BACKEND`, `LIBGL_ALWAYS_SOFTWARE`, `EGL_PLATFORM`, `MESA_LOADER_DRIVER_OVERRIDE`. gpui reads only these env vars: `GPUI_DEVICE_ID` (pick an adapter by PCI id) and `GPUI_FONTS_GAMMA` / `GPUI_FONTS_*_ENHANCED_CONTRAST`.

Four problems turned up. Each has a root cause and a fix:

1. **GL adapter: `no compatible surface formats`.** gpui hands wgpu an XCB window handle. wgpu's GLES/EGL backend cannot present to XCB surfaces, so GL is never usable on gpui X11 windows, whatever the env vars say. In practice Vulkan is required on Linux.

2. **Vulkan (lavapipe 21.2): `Limit 'max_color_attachments' value 4 is better than allowed 2`.**
   - gpui requests `Limits::downlevel_defaults()`.
   - wgpu-hal caps `max_color_attachments` by `maxFragmentCombinedOutputResources` (8), which it shares out across storage textures, storage buffers and color attachments. That leaves 2.
   - **Fix:** a one-line `[patch.crates-io]` of `gpui_renderer_wgpu` (`patches/gpui_renderer_wgpu.diff`):
     ```rust
     let required_limits = base_limits
         .using_resolution(adapter.limits())
         .using_alignment(adapter.limits())
         .or_worse_values_from(&adapter.limits()); // SPIKE PATCH
     ```
   - gpui only ever renders to 1 color attachment, so clamping is safe. This should be upstreamed. Real GPUs and newer Mesa don't hit it.

3. **Debug builds panic** in `ash`: `Unable to load cmd_begin_debug_utils_label_ext`.
   - `wgpu::InstanceFlags::default()` turns on DEBUG and VALIDATION when `wgpu-types` is built with debug_assertions.
   - Old lavapipe advertises debug-utils but doesn't provide the label functions.
   - **Fix, no source patch needed:**
     ```toml
     [profile.dev.package.wgpu-types]
     debug-assertions = false
     ```
   - Release builds are not affected.

4. **The window maps but stays pure black.**
   - gpui always picks a **32-bit ARGB visual** when one exists (`find_visuals` → `transparent`).
   - Mesa 21's lavapipe X11 WSI presents nothing to depth-32 windows. `get_current_texture` and `present` succeed, but no pixels show up.
   - **Fix:** run Xvfb with **`-extension Composite`**. Without Composite there is no depth-32 visual, so gpui falls back to depth 24 and logs "Unable to find a transparent visual". Then it renders.
   - `xvfb-run -a -s "-screen 0 1600x1000x24 -extension Composite"` should do the same thing.
   - Not tested: whether a real desktop with a compositor and real GPU drivers is affected. It very likely isn't.

These log lines are harmless under Xvfb:
- `Found no xinput mouse pointers` (the mouse still works)
- zbus `org.freedesktop.portal.Desktop` warnings
- `failed to load font ".SystemUIFont"` (gpui-component resolves it to Ubuntu)

Other option, not tried: upgrading Mesa (kisak PPA, lavapipe 23 and later) would probably remove the need for workarounds 2 and 4.

## Build numbers (12 cores, Rust 1.100.1)

| | Time / size |
|---|---|
| Clean `cargo build --bins` (debug, all deps) | **74 s** wall (500 s CPU) |
| Clean `cargo build --release --bins` | **144 s** wall (1292 s CPU) |
| Incremental debug after touching `main.rs` | **1.7 s** |
| Debug binary | **~830 MB** each (debuginfo; consider `debug = "line-tables-only"`) |
| Release binary | **49.7 MB** (shell), **49.1 MB** (term); stripped ≈ **35.5 MB** |
| `target/` after both profiles | ~11.7 GB |
| Dynamic deps | libxcb, libxkbcommon(-x11), libxcb-xkb, libc/libm/libdl/libpthread. Max symbol `GLIBC_2.30`, so it runs on 20.04. Vulkan is `dlopen`ed. |

No extra apt packages were needed beyond what was already installed.

## Cargo.toml that works

```toml
[dependencies]
gpui = "0.3.0"
# REQUIRED: gpui 0.3 ships no platform code; this crate supplies `application()`.
gpui_platform = { version = "0.3.0", default-features = false, features = ["x11", "wayland", "font-kit"] }
gpui-component = "1.0.0"        # default feature `gpui-pre` pins gpui =0.3.0
alacritty_terminal = "0.26.0"   # re-exports vte 0.15 as alacritty_terminal::vte
portable-pty = "0.9.0"
futures = "0.3"                 # mpsc channel from the PTY thread into gpui
env_logger = "0.11"             # RUST_LOG=gpui_renderer_wgpu=info shows adapter selection

[patch.crates-io]   # only for old software Vulkan, see above
gpui_renderer_wgpu = { path = "patches/gpui_renderer_wgpu" }

[profile.dev.package.wgpu-types]
debug-assertions = false
```

Optional gpui-component features:
- `tree-sitter` and `tree-sitter-<lang>`: syntax highlighting in `Editor`.
- `inspector`.

Upstream gpui recommends `[patch.crates-io]` entries for `calloop` and `khronos-egl` (Zed forks). See `gpui-0.3.0/README.md`.

## API cheat sheet (verified against the registry sources and compiled)

### App + window + gpui-component init + dark theme
```rust
use gpui::{prelude::*, App, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, Theme, ThemeMode};

fn main() {
    gpui_platform::application().run(|cx: &mut App| {   // NOT gpui::Application::new()
        gpui_component::init(cx);                        // before any window
        Theme::change(ThemeMode::Dark, None, cx);        // init() defaults to Light
        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        cx.open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            |window, cx| {
                let shell = cx.new(|cx| Shell::new(window, cx));
                cx.new(|cx| Root::new(shell, window, cx))   // Root MUST be the window root
            },
        )
        .detach_and_log_err(cx);   // open_window returns Task<Result<WindowHandle<_>>>; needs gpui::prelude::*
    });
}
```
- `Root` is `gpui_base::Root`, re-exported by gpui-component. It hosts dialogs, popovers, tooltips and context menus.
- Read theme colors with `use gpui_component::ActiveTheme;` then `cx.theme().background`. Other fields: `foreground`, `sidebar`, `border`, `muted_foreground`, `tab_bar`, …
- Layout helpers are `gpui_component::{h_flex, v_flex}`.

### TabBar / Tab
```rust
use gpui_component::tab::{Tab, TabBar};
TabBar::new("sessions")                       // id: impl Into<ElementId>
    .selected_index(self.session_ix)
    .on_click(cx.listener(|this, ix: &usize, _window, cx| { this.session_ix = *ix; cx.notify(); }))
    .child(Tab::new().label("Session 1"))     // Tab::new() takes NO id (context7 docs show Tab::new("id"); that is stale)
    .child(Tab::new().label("Session 2"));
TabBar::new("files").underline() /* .pill() .outline() .segmented() .folder() */ ...
```
- The signature is `on_click(Fn(&usize, &mut Window, &mut App))`, and `cx.listener(...)` fits it.
- When the bar has `on_click`, each Tab's own `on_click` is ignored.
- Also available: `.context_menu(|ix, menu, w, cx| menu…)`, `.prefix/.suffix`, `.menu(true)`, `.track_scroll(&ScrollHandle)`, and `Tab::new().icon(..).suffix(close_btn)`.

### Tree (file explorer)
```rust
use gpui_component::{list::ListItem, tree::{tree, TreeItem, TreeState}};
let items = vec![
    TreeItem::new("src", "src").expanded(true)        // (id, label)
        .child(TreeItem::new("src/main.rs", "main.rs")),
    TreeItem::new("Cargo.toml", "Cargo.toml"),
];
let state: Entity<TreeState> = cx.new(|cx| TreeState::new(cx).items(items));
// render:
tree(&state, |ix, entry, selected, _window, _cx| {
    ListItem::new(ix).selected(selected)
        .pl(px(8. + 12. * entry.depth() as f32))
        .child(format!("{}{}", if entry.is_folder() { if entry.is_expanded() {"▾ "} else {"▸ "} } else {"  "}, entry.item().label))
}).flex_1()
```
- Keyboard navigation, expand/collapse and selection are built in.
- The `TreeState` API includes `set_items`, `selected_item()`, `set_selected_index`, `reveal_item` and `scroll_to_item`. It emits `TreeEvent`.
- The tree does **not** indent rows for you. Use `entry.depth()`.

### Code editor (real editable body)
```rust
use gpui_component::input::{Editor, EditorState};
let editor = cx.new(|cx| EditorState::new(window, cx)       // needs &mut Window
    .line_number(true).default_value("fn main() {}\n"));   // also .language("rust"), .soft_wrap(), .searchable(), .tab_size(..)
// render:
div().flex_1().font_family("DejaVu Sans Mono").child(Editor::new(&editor).bordered(false).h_full())
```
- Read the text with `editor.read(cx).value(cx)`. Change it with `set_value(..)`.
- Syntax highlighting needs the `tree-sitter-rust` (or similar) feature.

### Custom painting with `canvas` (used for the terminal grid)
```rust
canvas(
    |_bounds, _window, _cx| (),                                  // prepaint -> state T
    move |bounds, (), window: &mut Window, cx: &mut App| {       // paint
        window.paint_quad(fill(Bounds::new(point(x, y), size(w, h)), hsla_color));
        let run = TextRun { len: text.len(), font: font("DejaVu Sans Mono"), color,
                            background_color: None, underline: None, strikethrough: None };
        let line = window.text_system().shape_line(text.into(), px(14.), &[run], None); // no '\n' allowed
        line.paint(point(x, y), px(18.), TextAlign::Left, None, window, cx).ok();
        let cell_w = window.text_system().shape_line("M".into(), px(14.), &[run_m], None).width;
    },
).size_full()
```
- `TextRun.len` is in **bytes**. Use one run per color span.
- Snapshot the data in `render()` and `move` it into the paint closure. The closure is `'static`.
- For production, write a proper `impl Element` that caches shaped lines and uses a fixed cell width (`force_width`).
- Font family: use a real installed name such as `"DejaVu Sans Mono"`. **`"monospace"` does not resolve** in gpui's font-kit backend.

### Background thread → notify the view
```rust
let (tx, mut rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
std::thread::spawn(move || { /* blocking read loop */ tx.unbounded_send(bytes).ok(); });
cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {     // runs on the main thread
    while let Some(mut batch) = rx.next().await {
        while let Ok(more) = rx.try_recv() { batch.extend(more); }     // coalesce bursts
        if this.update(cx, |t, cx| { t.parser.advance(&mut t.term, &batch); cx.notify(); }).is_err() { break; }
    }
}).detach();
// timers: cx.background_executor().timer(Duration::from_millis(600)).await;
// CPU work off the main thread: cx.background_executor().spawn(async move { .. }).await
// window-bound async: cx.spawn_in(window, async move |this, cx: &mut AsyncWindowContext| ..)
```
- Entities are `!Send`. Only channels or `Send` data cross threads. `WeakEntity::update` returns `Err` once the view is gone.

### Keyboard input
```rust
struct Terminal { focus: FocusHandle, .. }      // focus: cx.focus_handle()
div().track_focus(&self.focus)
     .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
         let ks = &ev.keystroke;   // ks.key: "enter","backspace","up","a",...; ks.key_char: Some("A"); ks.modifiers.control
         /* map to bytes, write to pty */ cx.stop_propagation();
     }))
// give focus at window creation: window.focus(&focus_handle, cx);
```
- For app-level shortcuts, use gpui `actions!` + `cx.bind_keys([KeyBinding::new("ctrl-s", Save, Some("Editor"))])` + `.key_context("Editor").on_action(cx.listener(..))`. The API is in gpui but was not exercised in this spike.

### alacritty_terminal 0.26 + portable-pty 0.9
```rust
use alacritty_terminal::{Term, event::{Event, EventListener}, grid::Dimensions,
    index::{Column, Line}, term::{Config, cell::Flags}, vte::ansi::{Processor, Color, NamedColor, Rgb}};
struct Dims; impl Dimensions for Dims { fn total_lines(&self)->usize{ROWS} fn screen_lines(&self)->usize{ROWS} fn columns(&self)->usize{COLS} }
// (term::test::TermSize exists, but it lives in a `test` module; prefer your own Dimensions type)
#[derive(Clone)] struct Listener(Arc<Mutex<Vec<u8>>>);
impl EventListener for Listener { fn send_event(&self, e: Event) { if let Event::PtyWrite(s) = e { /* queue, write back to pty */ } } }
let mut term = Term::new(Config::default(), &Dims, listener);
let mut parser: Processor = Processor::new();
parser.advance(&mut term, &bytes);                       // feed PTY output
let grid = term.grid(); let cell = &grid[Line(row as i32)][Column(col)];   // cell.c, cell.fg, cell.bg, cell.flags
let cur = grid.cursor.point;                             // also term.renderable_content() for display_iter/selection/cursor
term.colors()[NamedColor::Red] / [idx]                   // Option<Rgb> overrides from OSC; fall back to your palette
// resize: term.resize(Dims) + master.resize(PtySize{..})

let pair = portable_pty::native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
let mut cmd = CommandBuilder::new("bash"); cmd.env("TERM", "xterm-256color");
let child = pair.slave.spawn_command(cmd)?;  drop(pair.slave);
let reader = pair.master.try_clone_reader()?;      // Box<dyn Read + Send>: blocking, use a std thread
let writer = pair.master.take_writer()?;           // Box<dyn Write + Send>: keyboard bytes, PtyWrite replies
// keep pair.master alive (it's needed for resize); dropping it hangs up the shell
```
- Skip cells with `Flags::WIDE_CHAR_SPACER`.
- Swap fg/bg on `Flags::INVERSE`.
- Map `BOLD` + named colors 0–7 to bright colors.
- Indexed colors: 16–231 are the 6×6×6 cube (`55+40*x`), 232–255 are grays.
- The colors in the spike's `resolve()` are a minimal example and are not exhaustive. `DIM`, `UNDERLINE` and `ITALIC` are ignored.

## Gotchas (summary)
1. **`gpui` alone can't open windows.** Add the `gpui_platform` crate and call `gpui_platform::application()`.
2. `open_window` is **async** (returns a `Task`). Call `.detach_and_log_err(cx)`, which needs `gpui::prelude::*`.
3. gpui-component needs `gpui_component::init(cx)` and a `Root` as the window's root view. The theme starts **Light**, so call `Theme::change(ThemeMode::Dark, None, cx)`.
4. The crate tarball has no `examples/`. The context7 docs for gpui-kit are partly stale (`Tab::new("id")`). Trust `~/.cargo/registry/src/*/gpui-component-1.0.0/src` and `gpui-base-1.0.0/src`. Tree/Input state lives in `gpui-base` and is re-exported.
5. gpui-component 1.0 is the styled layer of **GPUI Kit**. The `gpui-kit` crate is an all-in-one alternative with `gpui_kit::open_window` and `gpui_kit::application`.
6. The Linux renderer is wgpu and Vulkan-only in practice (GL can't use the XCB surface). On old software Vulkan, apply the 3 workarounds above. Headless CI screenshots need Xvfb **without Composite**.
7. `"monospace"` is not a font family gpui can resolve. Name a concrete installed font.
8. Debug binaries are ~830 MB. Set `[profile.dev] debug = "line-tables-only"` or similar if disk or link time matters.

## Reproduce
```bash
cd gpui-spike
cargo build --bins
./shot.sh target/debug/gpui-spike shot_shell.png 6
./shot.sh target/debug/term shot_term.png 6
RUST_LOG=gpui_renderer_wgpu=info ./shot.sh target/debug/term x.png 5; cat run.log   # adapter selection log
```
