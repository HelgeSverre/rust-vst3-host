# Open or embed a plugin editor

Show a plugin's native GUI — either in its own OS window, or parented inside a window your
app already owns. Only plugins that ship an editor have one; check
[`Plugin::has_editor`](https://docs.rs/vst3-host/latest/vst3_host/plugin/struct.Plugin.html#method.has_editor)
first.

## Standalone window

[`PluginWindow`](https://docs.rs/vst3-host/latest/vst3_host/window/struct.PluginWindow.html)
creates a native top-level window, sizes it to the editor, and parents the plugin's view
into it. It takes an `Arc<Mutex<Plugin>>` because the window manages the editor's lifecycle
alongside whatever else holds the plugin.

```rust
use std::sync::{Arc, Mutex};
use vst3_host::{simple, PluginWindow};

# fn main() -> vst3_host::Result<()> {
let plugin = simple::load_plugin("/path/to/synth.vst3")?;
let plugin = Arc::new(Mutex::new(plugin));

let mut window = PluginWindow::new(plugin.clone());
window.open()?;        // creates the OS window and opens the editor in it
// ... your run loop drives the editor ...
window.close();        // also happens on drop
# Ok(())
# }
```

- **Call `open` on the main thread.** On macOS the window is an `NSWindow`, which AppKit
  requires you to create on the main thread; `open` returns an error otherwise.
- **Call `service_platform_events` once per frame while open.** This applies plugin-initiated
  resizes, Windows DPI changes, and on Linux/X11 pumps `WM_DELETE_WINDOW` close requests plus
  XEmbed embedder events (adopting asynchronously created/reparented plugin child windows and
  tracking `XEMBED_MAPPED`).
- `open` returns an error if the plugin has no editor (`"Plugin does not have a GUI
  editor"`).
- Dropping the `PluginWindow` closes the editor and destroys the OS window.

If you build editors and audio together, note that the window holds the same
`Arc<Mutex<Plugin>>` you use elsewhere — lock it to send MIDI or set parameters while the
GUI is up.

## Embed in a host window

To put the editor *inside* a window your application or UI framework already owns (one window,
not a separate editor window), use
[`EmbeddedEditor`](https://docs.rs/vst3-host/latest/vst3_host/embed/struct.EmbeddedEditor.html).
It parents the plugin's view as a child of your window and tracks a rectangle you give it
each frame.

Enable the lightweight `native-embed` feature to use `EmbeddedEditor` with any
`raw-window-handle` 0.6 windowing stack (`winit`, `tao`, `iced`, `gpui`, native AppKit/Win32/X11)
without pulling in `egui` (compatible with Rust 1.85):

```toml
vst3-host = { version = "...", features = ["native-embed"] }
```

If you use `egui`/`eframe`, enabling `egui-widgets` implies `native-embed` and adds `From`
conversions between `egui::Rect` and `EditorRect`:

```toml
vst3-host = { version = "...", features = ["egui-widgets"] }
```

[`EmbeddedEditor::embed`](https://docs.rs/vst3-host/latest/vst3_host/embed/struct.EmbeddedEditor.html#method.embed)
takes the plugin, the parent window's `RawWindowHandle`, and an
[`EditorRect`](https://docs.rs/vst3-host/latest/vst3_host/embed/struct.EditorRect.html)
(logical points, top-left origin):

```rust,ignore
use raw_window_handle::HasWindowHandle;
use vst3_host::{EditorRect, EmbeddedEditor};

// Once your host window exists:
let (w, h) = plugin.lock().unwrap().get_editor_size().unwrap_or((400, 300));
let rect = EditorRect { x: 0.0, y: 0.0, width: w as f32, height: h as f32 };

let handle = window.window_handle()?.as_raw();
let editor = EmbeddedEditor::embed(plugin.clone(), handle, rect)?;
```

Each frame, reserve the editor's area in your layout and feed the resulting rectangle to
[`set_rect`](https://docs.rs/vst3-host/latest/vst3_host/embed/struct.EmbeddedEditor.html#method.set_rect)
so the native view follows scroll and window resize (with `egui-widgets`, `rect.into()` converts
an `egui::Rect` directly):

```rust,ignore
let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
editor.set_rect(rect.into());
```

- **Call `embed` and `set_rect` on the UI/main thread** (where your event loop runs).
- Dropping the `EmbeddedEditor` (or letting it go out of scope) detaches the editor and
  removes the child view.

### Focus, visibility, and keyboard ownership

When embedding a native plugin editor inside a DAW or host UI, use the scoped visibility,
focus, and keyboard-routing helpers on `EmbeddedEditor` (or use `EditorFocusController` directly):

- `set_visible(bool)` / `is_visible()` hide or show the native child view without tearing down
  the plugin's `IPlugView`. Hiding revokes editor focus and returns `KeyRelease` obligations for
  any keys still held by the editor.
- `focus()` / `release_focus()` / `has_native_focus()` / `sync_focus()` / `bring_to_front()`
  manage native OS focus scoped strictly to the embedded child and parent window (no global OS
  event hooks).
- `set_focus_policy(EditorFocusPolicy)` and `reserve_host_shortcut(code, modifiers)` let plain
  text entry reach a focused plugin editor without swallowing host shortcuts (such as `Cmd+S` /
  `Ctrl+Z`).
- `route_key_down(event)` / `route_key_up(code)` track held keys per recipient, and
  `focus()`, `release_focus()`, `set_visible(false)`, `sync_focus()`, and
  `close_and_release_keys()` return `Vec<KeyRelease>` obligations so focus transfers or window
  teardown never leave stuck notes or held keys.

A full working example is in `vst3-host/examples/embedded_editor.rs`:

```bash
cargo run -p vst3-host --example embedded_editor --features egui-widgets
```

## Follow editor resize requests

Resizable editors ask the host to resize their container via VST3's `IPlugFrame`. Poll
[`take_editor_resize_request`](https://docs.rs/vst3-host/latest/vst3_host/plugin/struct.Plugin.html#method.take_editor_resize_request)
on your UI thread (each frame) while the editor is open; it returns the requested
`(width, height)` in pixels, or `None`:

```rust,ignore
if let Some((w, h)) = plugin.lock().unwrap().take_editor_resize_request() {
    // grow your container / EditorRect to match
    editor.set_rect(EditorRect { x: 0.0, y: 0.0, width: w as f32, height: h as f32 });
}
```

Only the in-process editor path reports resize requests.

## Caveats

- **Standalone isolated editors work on macOS, Windows, and Linux.** `PluginWindow` and
  `EmbeddedEditor` parent the plugin's view into a window in *your* process, so embedding works
  for in-process plugins only. Under [process isolation](../explanation/process-isolation.md),
  `Plugin::open_editor`, `close_editor`, `resize_editor`, `is_editor_open`,
  `attached_editor_size`, `attached_editor_can_resize`, and `service_run_loop` work on macOS
  (AppKit), Windows (Win32 + OLE STA), and Linux (X11/XCB + `IRunLoop`): the helper owns its
  own top-level editor window on its main UI thread while audio continues concurrently, and
  signals user-initiated window closure (`WM_CLOSE` / `WM_DELETE_WINDOW`). You cannot embed a
  helper-owned editor into a host window across the process boundary.
- **Embedding is verified interactively on macOS only.** `EmbeddedEditor` also has Windows
  (child `HWND`) and Linux/X11 (child window) implementations, but those embedding paths are
  not covered by the standalone-editor CI smoke tests; treat them as experimental. Wayland
  and other unsupported window handles return an error.
- **Pre-open queries can be expensive.** `get_editor_size` and `editor_can_resize` must create
  and immediately release a temporary view when no editor is attached. Some plugin views take
  seconds to construct. To avoid doing that, create the parent with a provisional size, call
  `open_editor`, then use `attached_editor_size` and `attached_editor_can_resize`. These return
  `None` when there is no attached view and never call `IEditController::createView`. Under
  process isolation, these queries inspect the helper's open editor window state via
  `QueryGuiState` once opened (and return `None` / `false` before `open_editor` or after the
  user or host closes the window).
- **`get_editor_size` is a hint.** Some plugins report a size before the editor is open;
  fall back to a default (e.g. `400x300`) and let `take_editor_resize_request` correct it.

If an editor fails to appear, use the
[editor troubleshooting checklist](troubleshoot.md#diagnose-editor-failures).
