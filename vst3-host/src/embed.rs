//! Embed a plugin editor inside any host window via [`RawWindowHandle`], as an alternative to the
//! standalone [`PluginWindow`](crate::PluginWindow).
//!
//! Instead of opening its own top-level OS window, the plugin's native editor view is parented as
//! a child of a window your application or UI framework already owns, positioned to track a region
//! you allocate. You provide the parent window's [`RawWindowHandle`] and a target rectangle (in
//! logical points, top-left origin) each frame.
//!
//! Enabled by the `native-embed` feature (which depends only on `raw-window-handle` and works on
//! the crate MSRV without pulling in `egui`). Enabling `egui-widgets` implies `native-embed` for
//! backwards compatibility and adds [`From`] conversions between [`EditorRect`] and `egui::Rect`.
//!
//! Implemented on macOS (verified), Windows, and Linux/X11. A Wayland `RawWindowHandle` is
//! rejected explicitly: VST 3.8 requires the host to provide a compositor connection through
//! `IWaylandHost`, not merely pass the application's system-compositor `wl_surface`. Other
//! platforms return an error from [`EmbeddedEditor::embed`].
//!
//! Sizing goes both ways. The host proposes a size through [`EmbeddedEditor::set_rect`] and the
//! plugin may adjust or refuse it; the plugin proposes one through
//! [`EmbeddedEditor::take_resize_request`], which the host should poll each frame and answer by
//! allocating that much space.
//!
//! ## Focus, visibility, and keyboard ownership
//!
//! Hosts that embed native plugin views need predictable keyboard arbitration so plugin text entry
//! works without swallowing host shortcuts or stranding held keys/notes across focus transfers,
//! hiding, or teardown. [`EditorFocusController`] models that contract in pure Rust (usable
//! standalone or through [`EmbeddedEditor`]), while [`EmbeddedEditor`] exposes scoped native
//! visibility, focus, and bring-to-front hooks without installing unconditional global OS event
//! taps or hooks.
//!
//! On Windows the parent window and its message loop remain owned by the UI framework, so this
//! type cannot intercept `WM_DPICHANGED`. Forward framework scale-factor changes explicitly with
//! [`Plugin::set_editor_scale_factor`](crate::Plugin::set_editor_scale_factor); the initial child
//! DPI is communicated automatically when embedding.
#![cfg(feature = "native-embed")]

use crate::error::{Error, Result};
use crate::plugin::Plugin;
use raw_window_handle::RawWindowHandle;
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

// The native child view/window the plugin's editor is parented into, per platform. All three
// expose the same lifecycle and focus/visibility surface so the cross-platform code below names
// only this.
#[cfg(target_os = "linux")]
use linux::LinuxEmbed as PlatformEmbed;
#[cfg(target_os = "macos")]
use macos::MacEmbed as PlatformEmbed;
#[cfg(target_os = "windows")]
use windows::WinEmbed as PlatformEmbed;

/// Upper bound on simultaneously tracked held keys per [`EditorFocusController`].
///
/// No physical keyboard can hold anywhere near this many keys at once; bounding the table ensures
/// synthetic or unbalanced key-down traffic cannot grow memory without limit.
const MAX_HELD_KEYS: usize = 256;

/// A rectangle in the host view's logical points, **top-left origin**.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EditorRect {
    /// Left edge, points from the window's left.
    pub x: f32,
    /// Top edge, points from the window's top.
    pub y: f32,
    /// Width in points.
    pub width: f32,
    /// Height in points.
    pub height: f32,
}

#[cfg(feature = "egui-widgets")]
impl From<egui::Rect> for EditorRect {
    fn from(rect: egui::Rect) -> Self {
        Self {
            x: rect.min.x,
            y: rect.min.y,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

#[cfg(feature = "egui-widgets")]
impl From<EditorRect> for egui::Rect {
    fn from(rect: EditorRect) -> Self {
        egui::Rect::from_min_size(
            egui::pos2(rect.x, rect.y),
            egui::vec2(rect.width, rect.height),
        )
    }
}

/// Which side currently owns keyboard input between the host window and an embedded editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyboardOwner {
    /// The host application owns keyboard input.
    #[default]
    Host,
    /// The embedded plugin editor owns keyboard input.
    Editor,
}

/// Policy governing how keyboard events are arbitrated between the host and an embedded editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditorFocusPolicy {
    /// The host always retains keyboard input; the embedded editor never captures keys.
    ///
    /// Useful when the host wants DAW shortcuts and virtual MIDI typing to take unconditional
    /// priority.
    HostPriority,
    /// When the editor is visible and focused, plain keys (including Shift-modified text entry,
    /// arrows, Backspace, Enter, Escape) route to the editor, while modifier shortcuts
    /// (`ctrl`, `alt`, or `meta`) and any explicitly reserved host shortcuts remain with the host.
    #[default]
    EditorWhenFocused,
    /// When the editor is visible and focused, all keys — including text-editing modifier combos
    /// such as Ctrl/Cmd+A/C/V/X — route to the editor, except shortcuts explicitly reserved by the
    /// host via [`EditorFocusController::reserve_host_shortcut`].
    EditorTextEntry,
}

/// Modifier keys active on a keyboard event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EditorKeyModifiers {
    /// Shift key is held.
    pub shift: bool,
    /// Control key is held.
    pub ctrl: bool,
    /// Alt / Option key is held.
    pub alt: bool,
    /// Command (macOS) / Super / Windows key is held.
    pub meta: bool,
}

impl EditorKeyModifiers {
    /// No modifier keys pressed.
    pub const NONE: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };

    /// Whether any command-shortcut modifier (`ctrl`, `alt`, or `meta`) is active.
    ///
    /// `shift` alone is excluded because Shift+character is ordinary text entry rather than a
    /// host command shortcut.
    pub const fn has_shortcut_modifier(self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

/// A platform-neutral keyboard press event used for host/editor ownership arbitration.
///
/// Callers supply whatever key code their windowing layer uses (HID usage, X11 keycode, Win32
/// virtual key, macOS keycode, or a musical-typing index) in [`Self::code`]. The controller pairs
/// each press with its release by `code` so focus changes, hiding, or teardown never strand held
/// keys or notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EditorKeyEvent {
    /// Host- or platform-defined key identifier.
    pub code: u32,
    /// Modifier keys active at the time of the key-down event.
    pub modifiers: EditorKeyModifiers,
    /// Whether this event is an OS auto-repeat while the key is already held.
    pub is_repeat: bool,
}

impl EditorKeyEvent {
    /// Construct a non-repeating key-down event for `code` and `modifiers`.
    pub const fn new(code: u32, modifiers: EditorKeyModifiers) -> Self {
        Self {
            code,
            modifiers,
            is_repeat: false,
        }
    }
}

/// Destination chosen for a keyboard event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyRoute {
    /// Route the key event to the host application (shortcuts, transport, musical typing).
    Host,
    /// Route the key event to the embedded plugin editor.
    Editor,
}

/// A synthetic key-release obligation emitted when focus changes, the editor is hidden, or the
/// editor window is torn down while keys are still held.
///
/// Delivering a matching release (e.g. a virtual MIDI note-off or key-up) to [`Self::owner`] for
/// each returned [`KeyRelease`] prevents stuck notes and stuck modifier/key states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyRelease {
    /// The side that received the original key-down and must now receive a release.
    pub owner: KeyboardOwner,
    /// Key code that was still held.
    pub code: u32,
}

/// Deterministic keyboard-ownership and held-key state machine for an embedded editor.
///
/// Tracks:
/// - visibility (a hidden editor can never hold focus or capture keyboard input),
/// - focus transfers between [`KeyboardOwner::Host`] and [`KeyboardOwner::Editor`],
/// - reserved host shortcuts that are never swallowed by the editor, and
/// - every currently held key's original recipient, so key-up events return to the side that
///   accepted key-down — even if modifiers change before release — and focus loss, hiding, or
///   teardown emits explicit [`KeyRelease`] obligations instead of leaving stuck keys or notes.
#[derive(Clone, Debug)]
pub struct EditorFocusController {
    policy: EditorFocusPolicy,
    owner: KeyboardOwner,
    visible: bool,
    reserved_shortcuts: Vec<(u32, EditorKeyModifiers)>,
    held: Vec<(u32, KeyboardOwner)>,
    /// Key codes synthetically released on focus loss, hiding, or teardown so OS auto-repeat
    /// key-downs do not re-arm a held key until a real key-up or non-repeat press arrives.
    suppressed_repeats: Vec<u32>,
}

impl Default for EditorFocusController {
    fn default() -> Self {
        Self::new(EditorFocusPolicy::default())
    }
}

impl EditorFocusController {
    /// Create a controller with the given [`EditorFocusPolicy`], initially visible and owned by
    /// the host.
    pub fn new(policy: EditorFocusPolicy) -> Self {
        Self {
            policy,
            owner: KeyboardOwner::Host,
            visible: true,
            reserved_shortcuts: Vec::new(),
            held: Vec::new(),
            suppressed_repeats: Vec::new(),
        }
    }

    /// The active focus/keyboard routing policy.
    pub fn policy(&self) -> EditorFocusPolicy {
        self.policy
    }

    /// Change the focus/keyboard routing policy.
    ///
    /// Already-held keys keep their recorded recipient so their upcoming key-up events stay
    /// balanced.
    pub fn set_policy(&mut self, policy: EditorFocusPolicy) {
        self.policy = policy;
    }

    /// Who currently owns keyboard input.
    pub fn owner(&self) -> KeyboardOwner {
        self.owner
    }

    /// Whether the editor is currently considered visible.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Currently held keys and the recipient that accepted each key-down, in press order.
    pub fn held_keys(&self) -> &[(u32, KeyboardOwner)] {
        &self.held
    }

    /// Whether any keys are currently tracked as held.
    pub fn has_held_keys(&self) -> bool {
        !self.held.is_empty()
    }

    /// Reserve a `(code, modifiers)` combination so it always routes to [`KeyRoute::Host`], even
    /// when the editor is focused in [`EditorFocusPolicy::EditorTextEntry`].
    pub fn reserve_host_shortcut(&mut self, code: u32, modifiers: EditorKeyModifiers) {
        let entry = (code, modifiers);
        if !self.reserved_shortcuts.contains(&entry) {
            self.reserved_shortcuts.push(entry);
        }
    }

    /// Remove a previously reserved host shortcut. Returns `true` if it was present.
    pub fn unreserve_host_shortcut(&mut self, code: u32, modifiers: EditorKeyModifiers) -> bool {
        if let Some(idx) = self
            .reserved_shortcuts
            .iter()
            .position(|&entry| entry == (code, modifiers))
        {
            self.reserved_shortcuts.swap_remove(idx);
            true
        } else {
            false
        }
    }

    /// Whether `(code, modifiers)` is explicitly reserved for the host.
    pub fn is_host_shortcut_reserved(&self, code: u32, modifiers: EditorKeyModifiers) -> bool {
        self.reserved_shortcuts.contains(&(code, modifiers))
    }

    /// Clear all explicitly reserved host shortcuts.
    pub fn clear_reserved_host_shortcuts(&mut self) {
        self.reserved_shortcuts.clear();
    }

    /// Transfer keyboard ownership to the embedded editor.
    ///
    /// Refused if the editor is currently hidden (returns an empty list and keeps
    /// [`KeyboardOwner::Host`]). When transitioning from [`KeyboardOwner::Host`] to
    /// [`KeyboardOwner::Editor`], drains and returns any keys currently held by the host so the
    /// host can release them (e.g. stop virtual-keyboard notes) before the editor takes focus.
    pub fn focus_editor(&mut self) -> Vec<KeyRelease> {
        if !self.visible || self.owner == KeyboardOwner::Editor {
            return Vec::new();
        }
        self.owner = KeyboardOwner::Editor;
        self.drain_held_for(KeyboardOwner::Host)
    }

    /// Return keyboard ownership to the host application.
    ///
    /// When transitioning from [`KeyboardOwner::Editor`] to [`KeyboardOwner::Host`], drains and
    /// returns any keys currently held by the editor so they do not stick after focus leaves.
    pub fn focus_host(&mut self) -> Vec<KeyRelease> {
        if self.owner == KeyboardOwner::Host {
            return Vec::new();
        }
        self.owner = KeyboardOwner::Host;
        self.drain_held_for(KeyboardOwner::Editor)
    }

    /// Update editor visibility.
    ///
    /// Hiding the editor (`visible == false`) revokes editor keyboard ownership and returns
    /// [`KeyRelease`] obligations for any keys still held by the editor. Showing the editor again
    /// (`visible == true`) does not automatically steal focus from the host.
    pub fn set_visible(&mut self, visible: bool) -> Vec<KeyRelease> {
        self.visible = visible;
        if !visible {
            self.owner = KeyboardOwner::Host;
            self.drain_held_for(KeyboardOwner::Editor)
        } else {
            Vec::new()
        }
    }

    /// Reconcile keyboard ownership with a polled native OS focus state.
    ///
    /// If the editor is hidden, `native_focused` is ignored and ownership stays with the host.
    /// Returns any [`KeyRelease`] obligations produced by a focus transition.
    pub fn sync_focus(&mut self, native_focused: bool) -> Vec<KeyRelease> {
        if native_focused && self.visible {
            self.focus_editor()
        } else {
            self.focus_host()
        }
    }

    /// Decide where a key-down event should be routed and record the held key.
    ///
    /// If `event.code` is already tracked as held (e.g. OS auto-repeat), the event stays on the
    /// original owner without duplicating the held-key entry.
    ///
    /// If `event.is_repeat` is `true` for a key that was synthetically released on focus loss,
    /// hiding, or teardown (before a real key-up or non-repeat press arrives), the repeat does
    /// not re-arm a held-key entry so it cannot leave a stuck key or note.
    pub fn on_key_down(&mut self, event: EditorKeyEvent) -> KeyRoute {
        if let Some(&(_, existing_owner)) = self.held.iter().find(|(code, _)| *code == event.code) {
            return route_for(existing_owner);
        }

        if event.is_repeat && self.suppressed_repeats.contains(&event.code) {
            return self.classify_key(event);
        }

        self.clear_suppressed_repeat(event.code);

        let route = self.classify_key(event);
        let owner = owner_for(route);
        if self.held.len() < MAX_HELD_KEYS {
            self.held.push((event.code, owner));
        }
        route
    }

    /// Resolve a key-up event for `code`, returning the owner that originally accepted key-down.
    ///
    /// Returns `None` if `code` is not currently tracked as held (for example, it was already
    /// synthetically released on focus transfer, hide, or teardown), so the caller can drop stray
    /// releases instead of forwarding an unmatched key-up to the wrong recipient.
    pub fn on_key_up(&mut self, code: u32) -> Option<KeyRoute> {
        self.clear_suppressed_repeat(code);
        let idx = self
            .held
            .iter()
            .position(|(held_code, _)| *held_code == code)?;
        let (_, owner) = self.held.remove(idx);
        Some(route_for(owner))
    }

    /// Tear down the editor's focus session, resetting visibility and ownership to the host and
    /// draining **all** held keys in press order so nothing can remain stuck when closing the
    /// editor window.
    pub fn teardown(&mut self) -> Vec<KeyRelease> {
        self.visible = false;
        self.owner = KeyboardOwner::Host;
        let released: Vec<KeyRelease> = self
            .held
            .drain(..)
            .map(|(code, owner)| KeyRelease { owner, code })
            .collect();
        for release in &released {
            self.suppress_repeat(release.code);
        }
        released
    }

    fn suppress_repeat(&mut self, code: u32) {
        if !self.suppressed_repeats.contains(&code) && self.suppressed_repeats.len() < MAX_HELD_KEYS
        {
            self.suppressed_repeats.push(code);
        }
    }

    fn clear_suppressed_repeat(&mut self, code: u32) {
        if let Some(idx) = self.suppressed_repeats.iter().position(|&c| c == code) {
            self.suppressed_repeats.swap_remove(idx);
        }
    }

    fn classify_key(&self, event: EditorKeyEvent) -> KeyRoute {
        if !self.visible || self.owner == KeyboardOwner::Host {
            return KeyRoute::Host;
        }
        if self.is_host_shortcut_reserved(event.code, event.modifiers) {
            return KeyRoute::Host;
        }
        match self.policy {
            EditorFocusPolicy::HostPriority => KeyRoute::Host,
            EditorFocusPolicy::EditorWhenFocused => {
                if event.modifiers.has_shortcut_modifier() {
                    KeyRoute::Host
                } else {
                    KeyRoute::Editor
                }
            }
            EditorFocusPolicy::EditorTextEntry => KeyRoute::Editor,
        }
    }

    fn drain_held_for(&mut self, target: KeyboardOwner) -> Vec<KeyRelease> {
        let mut releases = Vec::new();
        self.held.retain(|&(code, owner)| {
            if owner == target {
                releases.push(KeyRelease { owner, code });
                false
            } else {
                true
            }
        });
        for release in &releases {
            self.suppress_repeat(release.code);
        }
        releases
    }
}

const fn route_for(owner: KeyboardOwner) -> KeyRoute {
    match owner {
        KeyboardOwner::Host => KeyRoute::Host,
        KeyboardOwner::Editor => KeyRoute::Editor,
    }
}

const fn owner_for(route: KeyRoute) -> KeyboardOwner {
    match route {
        KeyRoute::Host => KeyboardOwner::Host,
        KeyRoute::Editor => KeyboardOwner::Editor,
    }
}

/// The most recent size negotiation with the plugin: what the host asked for, and what the
/// plugin's `checkSizeConstraint` answered (or the fallback used when it refused outright).
#[derive(Clone, Copy)]
struct NegotiatedSize {
    requested: (i32, i32),
    accepted: (i32, i32),
}

/// A plugin editor embedded into a host window. Drop it (or call [`Self::close`]) to detach
/// the editor and remove the child view.
///
/// Not `Sync`: it caches the last negotiated size in a [`Cell`] and focus/keyboard state in a
/// [`RefCell`], and every method belongs on the UI thread that owns the parent window anyway.
pub struct EmbeddedEditor {
    plugin: Arc<Mutex<Plugin>>,
    /// Cached so a host that calls [`Self::set_rect`] every frame does not send the plugin an
    /// `onSize` for a size it already answered.
    negotiated: Cell<Option<NegotiatedSize>>,
    /// Host/editor focus, visibility, shortcut reservation, and held-key tracking.
    focus: RefCell<EditorFocusController>,
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    inner: PlatformEmbed,
}

impl EmbeddedEditor {
    /// Embed `plugin`'s editor as a child of `parent`, at `rect`.
    ///
    /// Must be called on the UI/main thread (where your event loop runs). `parent` is the
    /// host window's handle (from `winit`, `eframe`, native AppKit/Win32/X11, etc.).
    ///
    /// On Windows, continue forwarding later DPI/scale changes through
    /// [`Plugin::set_editor_scale_factor`](crate::Plugin::set_editor_scale_factor). An embedded
    /// child does not own the parent framework's window procedure.
    ///
    /// Sizing the editor to `rect` is best-effort: a fixed-size editor, or one behind process
    /// isolation (where resize requests are not marshalled), keeps its own size and the embed
    /// still succeeds. Read the size the child actually got back from
    /// [`Self::try_set_rect`].
    pub fn embed(
        plugin: Arc<Mutex<Plugin>>,
        parent: RawWindowHandle,
        rect: EditorRect,
    ) -> Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            let inner = PlatformEmbed::new(&plugin, parent, rect)?;
            Ok(Self::sized(plugin, inner, rect))
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            let _ = (&plugin, parent, rect);
            Err(Error::Other(
                "editor embedding is not implemented on this platform".to_string(),
            ))
        }
    }

    /// Assemble the editor and apply the caller's initial rectangle, tolerating a plugin that
    /// declines the size — the view is attached either way, so failing here would throw away a
    /// working editor over a cosmetic mismatch.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    fn sized(plugin: Arc<Mutex<Plugin>>, inner: PlatformEmbed, rect: EditorRect) -> Self {
        let editor = Self {
            plugin,
            negotiated: Cell::new(None),
            focus: RefCell::new(EditorFocusController::default()),
            inner,
        };
        if let Err(error) = editor.try_set_rect(rect) {
            log::warn!(
                "embedded editor kept its own size, the requested one was declined: {error} \
                 (call EmbeddedEditor::try_set_rect to read the size in effect)"
            );
        }
        editor
    }

    /// Reposition/resize the embedded editor to track `rect`. Call each frame so the editor
    /// follows the host layout (scroll, window resize).
    ///
    /// The position always follows `rect`. The *size* is whatever the plugin accepts: a
    /// fixed-size editor keeps its own dimensions, so the child view may be smaller or larger
    /// than the rectangle you asked for. Use [`Self::try_set_rect`] to learn which.
    ///
    /// Implemented on macOS, Windows and Linux/X11 — the same platforms
    /// [`Self::embed`] supports. A no-op on any other platform, where `embed` cannot have
    /// succeeded in the first place.
    pub fn set_rect(&self, rect: EditorRect) {
        let _ = self.try_set_rect(rect);
    }

    /// Fallible variant of [`Self::set_rect`] that reports a rejected resize.
    ///
    /// On success the returned rectangle carries the dimensions the plugin accepted after
    /// applying its `checkSizeConstraint` rules, which may be smaller or larger than the ones
    /// requested. On failure the child view has still been moved to `rect`'s position and kept
    /// at the last size the plugin accepted — a plugin that refuses to resize does not stop the
    /// editor from tracking the host layout.
    ///
    /// Repeating the same size is cheap: the plugin is only asked when the requested dimensions
    /// differ from the last ones it answered.
    pub fn try_set_rect(&self, rect: EditorRect) -> Result<EditorRect> {
        let requested = validated_size(rect)?;

        // Already negotiated: move the child, skip the COM round-trip. Host layouts call this
        // every frame and an `onSize` per frame is spam the plugin has to redraw for.
        if let Some(previous) = self.negotiated.get() {
            if previous.requested == requested {
                return Ok(self.place(rect, previous.accepted));
            }
        }

        // VST 3 order: the container the view lives in takes its new size first, then the view
        // is told about it (`IPlugView::onSize`, via `Plugin::resize_editor`).
        self.place(rect, requested);

        let outcome = self.negotiate(requested);
        let accepted = match &outcome {
            Ok(accepted) => *accepted,
            // Refusal is not fatal. Fall back to the size the plugin last accepted, else the
            // size it reports for itself, else leave the container where we just put it.
            Err(_) => self.fallback_size().unwrap_or(requested),
        };
        self.negotiated.set(Some(NegotiatedSize {
            requested,
            accepted,
        }));

        let placed = if accepted == requested {
            EditorRect {
                width: requested.0 as f32,
                height: requested.1 as f32,
                ..rect
            }
        } else {
            self.place(rect, accepted)
        };
        outcome.map(|_| placed)
    }

    /// Poll for a resize the *plugin* asked for through VST 3's `IPlugFrame::resizeView`, in
    /// pixels, consuming it.
    ///
    /// An embedded editor cannot resize the host's layout on its own. Call this each frame
    /// while the editor is open; when it answers, allocate that much space in your UI and feed
    /// the resulting rectangle back through [`Self::set_rect`]. Ignoring it leaves the plugin's
    /// view drawing at a size its container does not match (clipped or letterboxed).
    ///
    /// Returns `None` when nothing is pending, when the plugin mutex is momentarily held
    /// elsewhere (the request stays queued for the next poll), and always for a
    /// process-isolated plugin, whose editor is not bridged across the boundary.
    pub fn take_resize_request(&self) -> Option<(i32, i32)> {
        try_lock(&self.plugin)?.take_editor_resize_request()
    }

    /// Show or hide the embedded native child view without detaching the plugin's editor.
    ///
    /// Hiding returns native focus to the parent window if the editor held it, updates the
    /// internal [`EditorFocusController`], and returns any [`KeyRelease`] obligations for keys
    /// still held by the editor.
    pub fn set_visible(&self, visible: bool) -> Vec<KeyRelease> {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        self.inner.set_visible(visible);
        self.focus.borrow_mut().set_visible(visible)
    }

    /// Whether the embedded native child view is currently visible.
    pub fn is_visible(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            self.inner.is_visible()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            self.focus.borrow().is_visible()
        }
    }

    /// Request native OS keyboard focus for the embedded editor child view.
    ///
    /// Does nothing if the editor is currently hidden. When focus transfers from the host to the
    /// editor, returns [`KeyRelease`] obligations for any keys still held by the host.
    pub fn focus(&self) -> Vec<KeyRelease> {
        if !self.is_visible() {
            return Vec::new();
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        let focused = self.inner.focus();
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let focused = false;

        if focused {
            self.focus.borrow_mut().focus_editor()
        } else {
            Vec::new()
        }
    }

    /// Return native OS keyboard focus from the embedded editor back to the parent host window.
    ///
    /// Returns [`KeyRelease`] obligations for any keys still held by the editor.
    pub fn release_focus(&self) -> Vec<KeyRelease> {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        let _ = self.inner.release_focus();
        self.focus.borrow_mut().focus_host()
    }

    /// Query whether the OS currently directs keyboard focus to the embedded child view (or any
    /// descendant native control inside it, such as a plugin text field).
    ///
    /// Scoped strictly to the embedded child view; installs no global OS event hook.
    pub fn has_native_focus(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            self.inner.has_native_focus()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            false
        }
    }

    /// Poll [`Self::has_native_focus`] and reconcile the internal [`EditorFocusController`].
    ///
    /// Call from the host UI loop so mouse clicks inside or outside the native plugin view keep
    /// keyboard ownership synchronized and emit [`KeyRelease`] obligations whenever focus shifts.
    pub fn sync_focus(&self) -> Vec<KeyRelease> {
        let native_focused = self.has_native_focus();
        self.focus.borrow_mut().sync_focus(native_focused)
    }

    /// Bring the embedded editor's native surface to the front within its host window (and, on
    /// macOS, order its host window forward) when visible.
    pub fn bring_to_front(&self) {
        if !self.is_visible() {
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        self.inner.bring_to_front();
    }

    /// Current keyboard owner tracked by this editor's focus controller.
    pub fn keyboard_owner(&self) -> KeyboardOwner {
        self.focus.borrow().owner()
    }

    /// Active [`EditorFocusPolicy`] for this editor.
    pub fn focus_policy(&self) -> EditorFocusPolicy {
        self.focus.borrow().policy()
    }

    /// Update the [`EditorFocusPolicy`] for this editor.
    pub fn set_focus_policy(&self, policy: EditorFocusPolicy) {
        self.focus.borrow_mut().set_policy(policy);
    }

    /// Reserve a host shortcut so it is never routed to the embedded editor.
    pub fn reserve_host_shortcut(&self, code: u32, modifiers: EditorKeyModifiers) {
        self.focus
            .borrow_mut()
            .reserve_host_shortcut(code, modifiers);
    }

    /// Remove a previously reserved host shortcut. Returns `true` if it was present.
    pub fn unreserve_host_shortcut(&self, code: u32, modifiers: EditorKeyModifiers) -> bool {
        self.focus
            .borrow_mut()
            .unreserve_host_shortcut(code, modifiers)
    }

    /// Arbitrate a key-down event between host and embedded editor using the active
    /// [`EditorFocusPolicy`], reserved shortcuts, and held-key table.
    pub fn route_key_down(&self, event: EditorKeyEvent) -> KeyRoute {
        self.focus.borrow_mut().on_key_down(event)
    }

    /// Resolve a key-up event to the recipient that accepted the original key-down, or `None` if
    /// the key is not currently tracked as held.
    pub fn route_key_up(&self, code: u32) -> Option<KeyRoute> {
        self.focus.borrow_mut().on_key_up(code)
    }

    /// Detach the editor, remove the child view, and return all remaining [`KeyRelease`]
    /// obligations so no held keys or notes can stick after teardown.
    pub fn close_and_release_keys(self) -> Vec<KeyRelease> {
        let releases = self.focus.borrow_mut().teardown();
        drop(self);
        releases
    }

    /// Ask the plugin to accept `size`, reporting what it settled on.
    fn negotiate(&self, (width, height): (i32, i32)) -> Result<(i32, i32)> {
        self.plugin
            .lock()
            .map_err(|_| Error::Other("plugin lock poisoned".to_string()))?
            .resize_editor(width, height)
    }

    /// The size to keep when the plugin refuses a resize.
    fn fallback_size(&self) -> Option<(i32, i32)> {
        if let Some(previous) = self.negotiated.get() {
            return Some(previous.accepted);
        }
        try_lock(&self.plugin)?.get_editor_size().ok()
    }

    /// Move the native child to `rect`'s position at `size`, and report the rectangle applied.
    fn place(&self, rect: EditorRect, size: (i32, i32)) -> EditorRect {
        let placed = EditorRect {
            width: size.0 as f32,
            height: size.1 as f32,
            ..rect
        };
        // The plugin lock is deliberately not held here. On Windows, resizing the HWND may
        // synchronously dispatch window messages back into host code.
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        self.inner.set_rect(placed);
        placed
    }

    /// Detach the editor and remove the child view (also done on drop).
    pub fn close(self) {}
}

impl Drop for EmbeddedEditor {
    fn drop(&mut self) {
        let _ = self.focus.borrow_mut().teardown();
        // Return OS focus to the parent before detaching the plugin's view, then close the editor
        // before `inner`'s `Drop` destroys the platform child view.
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if self.inner.has_native_focus() {
            let _ = self.inner.release_focus();
        }
        if let Ok(mut p) = self.plugin.lock() {
            let _ = p.close_editor();
        }
    }
}

/// Reject rectangles a native window system cannot represent, and round the size to pixels.
fn validated_size(rect: EditorRect) -> Result<(i32, i32)> {
    let finite = rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite();
    if !finite
        || rect.width <= 0.0
        || rect.height <= 0.0
        || rect.width > i32::MAX as f32
        || rect.height > i32::MAX as f32
    {
        return Err(Error::Other(
            "embedded editor rectangle must be finite with positive dimensions".to_string(),
        ));
    }
    Ok((rect.width.round() as i32, rect.height.round() as i32))
}

/// Take the plugin lock without blocking, recovering a lock poisoned by an unrelated panic.
///
/// Used by the per-frame polls: the audio callback holds this mutex for each block, and
/// stalling the UI thread behind it would stutter the host. Missing a frame costs nothing —
/// both callers retry.
fn try_lock(plugin: &Mutex<Plugin>) -> Option<std::sync::MutexGuard<'_, Plugin>> {
    match plugin.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::{rc::Retained, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    pub struct MacEmbed {
        parent: Retained<NSView>,
        child: Retained<NSView>,
    }

    impl MacEmbed {
        pub fn new(
            plugin: &Arc<Mutex<Plugin>>,
            parent: RawWindowHandle,
            rect: EditorRect,
        ) -> Result<Self> {
            let mtm = MainThreadMarker::new().ok_or_else(|| {
                Error::Other("editor embedding must run on the main thread".to_string())
            })?;
            let RawWindowHandle::AppKit(h) = parent else {
                return Err(Error::Other(
                    "expected an AppKit window handle for the parent".to_string(),
                ));
            };
            // SAFETY: The host owns `ns_view` for the lifetime of this embed; retaining it ensures
            // our reference remains valid until `Drop`.
            let parent: Retained<NSView> =
                unsafe { Retained::retain(h.ns_view.as_ptr() as *mut NSView) }
                    .ok_or_else(|| Error::Other("null parent NSView".to_string()))?;

            // Create the container child view the plugin attaches into.
            let frame = NSRect::new(
                NSPoint::new(rect.x as f64, 0.0),
                NSSize::new(rect.width as f64, rect.height as f64),
            );
            let child = NSView::initWithFrame(NSView::alloc(mtm), frame);
            parent.addSubview(&child);

            // SAFETY: `child` is a live NSView, retained by this `MacEmbed` for as long as the
            // editor is attached — `Drop` removes it from its superview only after
            // `EmbeddedEditor::drop` has closed the editor.
            let handle = unsafe {
                crate::plugin::WindowHandle::from_nsview(
                    Retained::as_ptr(&child) as *mut std::ffi::c_void
                )
            };
            let open_result = plugin
                .lock()
                .map_err(|_| Error::Other("plugin lock poisoned".to_string()))
                .and_then(|mut plugin| plugin.open_editor(handle));
            if let Err(err) = open_result {
                child.removeFromSuperview();
                return Err(err);
            }

            Ok(Self { parent, child })
        }

        pub fn set_rect(&self, rect: EditorRect) {
            // Convert top-left origin coordinates to the parent view's coordinate space. AppKit
            // views are bottom-left origin unless flipped, so flip Y against the parent's
            // current height (which changes as the window resizes).
            let flipped = self.parent.isFlipped();
            let parent_height = self.parent.bounds().size.height;
            let y = if flipped {
                rect.y as f64
            } else {
                parent_height - (rect.y + rect.height) as f64
            };
            let frame = NSRect::new(
                NSPoint::new(rect.x as f64, y),
                NSSize::new(rect.width as f64, rect.height as f64),
            );
            self.child.setFrame(frame);
        }

        pub fn set_visible(&self, visible: bool) {
            if !visible && self.has_native_focus() {
                let _ = self.release_focus();
            }
            self.child.setHidden(!visible);
        }

        pub fn is_visible(&self) -> bool {
            !self.child.isHidden()
        }

        pub fn has_native_focus(&self) -> bool {
            let Some(window) = self.child.window() else {
                return false;
            };
            let Some(responder) = window.firstResponder() else {
                return false;
            };
            responder
                .downcast::<NSView>()
                .is_ok_and(|view| view.isDescendantOf(&self.child))
        }

        pub fn focus(&self) -> bool {
            if self.child.isHidden() {
                return false;
            }
            let Some(window) = self.child.window() else {
                return false;
            };
            window.makeFirstResponder(Some(&self.child))
        }

        pub fn release_focus(&self) -> bool {
            let Some(window) = self.child.window() else {
                return false;
            };
            window.makeFirstResponder(Some(&self.parent))
        }

        pub fn bring_to_front(&self) {
            if let Some(window) = self.child.window() {
                window.orderFront(None);
            }
        }
    }

    impl Drop for MacEmbed {
        fn drop(&mut self) {
            if self.has_native_focus() {
                let _ = self.release_focus();
            }
            self.child.removeFromSuperview();
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use std::sync::OnceLock;
    use winapi::shared::minwindef::{FARPROC, UINT};
    use winapi::shared::windef::HWND;
    use winapi::um::libloaderapi::{GetModuleHandleW, GetProcAddress};
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    use winapi::um::winuser::{
        AttachThreadInput, CreateWindowExW, DefWindowProcW, DestroyWindow, GetFocus,
        GetWindowThreadProcessId, IsChild, IsWindowVisible, RegisterClassExW, SetFocus,
        SetWindowPos, ShowWindow, CS_HREDRAW, CS_VREDRAW, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WNDCLASSEXW, WS_CHILD, WS_VISIBLE,
    };

    /// RAII guard for cross-thread `AttachThreadInput` when a host parent `HWND` lives on a
    /// different UI thread than the embedded child window. Ensures focus, mouse capture, and IME
    /// behave like a same-thread child and always detaches on error or drop.
    struct AttachedThreadInput {
        owner_thread: u32,
        parent_thread: u32,
        attached: bool,
    }

    impl AttachedThreadInput {
        unsafe fn attach(parent_hwnd: HWND) -> Self {
            let owner_thread = GetCurrentThreadId();
            let parent_thread = GetWindowThreadProcessId(parent_hwnd, std::ptr::null_mut());
            let attached = owner_thread != 0
                && parent_thread != 0
                && owner_thread != parent_thread
                && AttachThreadInput(owner_thread, parent_thread, 1) != 0;
            Self {
                owner_thread,
                parent_thread,
                attached,
            }
        }
    }

    impl Drop for AttachedThreadInput {
        fn drop(&mut self) {
            if self.attached {
                // SAFETY: `owner_thread` and `parent_thread` were attached by `Self::attach`.
                unsafe {
                    AttachThreadInput(self.owner_thread, self.parent_thread, 0);
                }
            }
        }
    }

    type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> UINT;

    /// Dynamically resolve `user32.dll!GetDpiForWindow` so hosts on older Windows releases without
    /// per-monitor v2 DPI exports still load cleanly.
    fn window_dpi(hwnd: HWND) -> Option<u32> {
        static PROC: OnceLock<Option<GetDpiForWindowFn>> = OnceLock::new();
        let func = *PROC.get_or_init(|| {
            // SAFETY: `GetModuleHandleW` / `GetProcAddress` resolve the well-known `user32.dll`
            // export whose ABI matches `GetDpiForWindowFn`.
            unsafe {
                let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
                let module = GetModuleHandleW(user32.as_ptr());
                if module.is_null() {
                    return None;
                }
                let sym = GetProcAddress(module, c"GetDpiForWindow".as_ptr());
                if sym.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<FARPROC, GetDpiForWindowFn>(sym))
                }
            }
        });
        let dpi = func.map(|f| unsafe { f(hwnd) }).unwrap_or(0);
        (dpi > 0).then_some(dpi)
    }

    /// A plugin editor embedded as a child `HWND` of the host window.
    pub struct WinEmbed {
        parent: HWND,
        child: HWND,
        // Dropped automatically after `WinEmbed::drop` destroys `child`.
        _thread_input: AttachedThreadInput,
    }

    impl WinEmbed {
        pub fn new(
            plugin: &Arc<Mutex<Plugin>>,
            parent: RawWindowHandle,
            rect: EditorRect,
        ) -> Result<Self> {
            let RawWindowHandle::Win32(h) = parent else {
                return Err(Error::Other(
                    "expected a Win32 window handle for the parent".to_string(),
                ));
            };
            unsafe {
                let parent_hwnd = h.hwnd.get() as HWND;
                let thread_input = AttachedThreadInput::attach(parent_hwnd);
                let hinstance = GetModuleHandleW(std::ptr::null());

                // Register a child window class (idempotent across calls).
                let class_name: Vec<u16> = "VST3EmbeddedEditor\0".encode_utf16().collect();
                let mut wc: WNDCLASSEXW = std::mem::zeroed();
                wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
                wc.style = CS_HREDRAW | CS_VREDRAW;
                wc.lpfnWndProc = Some(DefWindowProcW);
                wc.hInstance = hinstance;
                wc.lpszClassName = class_name.as_ptr();
                RegisterClassExW(&wc);

                let child = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    std::ptr::null(),
                    WS_CHILD | WS_VISIBLE,
                    rect.x as i32,
                    rect.y as i32,
                    rect.width as i32,
                    rect.height as i32,
                    parent_hwnd,
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null_mut(),
                );
                if child.is_null() {
                    return Err(Error::Other("Failed to create child window".to_string()));
                }

                // SAFETY: `child` was just created above and null-checked; it is destroyed only
                // after the editor is detached (the error arm below, or `Drop`).
                let handle = crate::plugin::WindowHandle::from_hwnd(child as *mut std::ffi::c_void);
                let mut plugin = plugin
                    .lock()
                    .map_err(|_| Error::Other("plugin lock poisoned".to_string()))?;
                if let Some(dpi) = window_dpi(child) {
                    if let Err(error) = plugin.set_editor_scale_factor(dpi as f32 / 96.0) {
                        drop(plugin);
                        DestroyWindow(child);
                        return Err(error);
                    }
                }
                if let Err(e) = plugin.open_editor(handle) {
                    drop(plugin);
                    DestroyWindow(child);
                    return Err(e);
                }
                drop(plugin);
                ShowWindow(child, SW_SHOW);
                Ok(Self {
                    parent: parent_hwnd,
                    child,
                    _thread_input: thread_input,
                })
            }
        }

        pub fn set_rect(&self, rect: EditorRect) {
            // SAFETY: `self.child` is owned and live until `Drop`. `SWP_NOACTIVATE` ensures
            // per-frame layout updates never steal keyboard focus from the host.
            unsafe {
                SetWindowPos(
                    self.child,
                    std::ptr::null_mut(),
                    rect.x as i32,
                    rect.y as i32,
                    rect.width as i32,
                    rect.height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        pub fn set_visible(&self, visible: bool) {
            if !visible && self.has_native_focus() {
                let _ = self.release_focus();
            }
            // SAFETY: `self.child` is live until `Drop`.
            unsafe {
                ShowWindow(self.child, if visible { SW_SHOW } else { SW_HIDE });
            }
        }

        pub fn is_visible(&self) -> bool {
            // SAFETY: `self.child` is live until `Drop`.
            unsafe { IsWindowVisible(self.child) != 0 }
        }

        pub fn has_native_focus(&self) -> bool {
            // SAFETY: `GetFocus` and `IsChild` operate on thread-owned HWNDs.
            unsafe {
                let focused = GetFocus();
                !focused.is_null() && (focused == self.child || IsChild(self.child, focused) != 0)
            }
        }

        pub fn focus(&self) -> bool {
            if !self.is_visible() {
                return false;
            }
            // SAFETY: `self.child` is live until `Drop`.
            unsafe {
                SetFocus(self.child);
            }
            self.has_native_focus()
        }

        pub fn release_focus(&self) -> bool {
            // SAFETY: `self.parent` is the live host parent HWND for the lifetime of this embed.
            unsafe {
                SetFocus(self.parent);
            }
            !self.has_native_focus()
        }

        pub fn bring_to_front(&self) {
            // SAFETY: `self.child` is live until `Drop`.
            unsafe {
                SetWindowPos(
                    self.child,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    impl Drop for WinEmbed {
        fn drop(&mut self) {
            if self.has_native_focus() {
                let _ = self.release_focus();
            }
            // SAFETY: `EmbeddedEditor::drop` has already detached the plugin view.
            unsafe {
                DestroyWindow(self.child);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use xcb::{x, Xid, XidNew};

    const WAYLAND_UNSUPPORTED: &str = "Wayland VST3 editor embedding requires a host compositor \
        plus IWaylandHost/IWaylandFrame; a RawWindowHandle supplies only the system-compositor \
        wl_surface, so this host cannot attach it safely";

    /// Maximum X11 ancestor walk depth when checking whether focus lies inside the embedded child.
    const MAX_X11_ANCESTOR_DEPTH: usize = 16;

    fn x11_parent_id(parent: RawWindowHandle) -> Result<u32> {
        match parent {
            RawWindowHandle::Xcb(handle) => Ok(handle.window.get()),
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window)
                .map_err(|_| Error::Other("Xlib parent window id exceeds 32 bits".to_string())),
            RawWindowHandle::Wayland(_) => Err(Error::Other(WAYLAND_UNSUPPORTED.to_string())),
            _ => Err(Error::Other(
                "expected an X11 (Xcb/Xlib) window handle for the parent".to_string(),
            )),
        }
    }

    /// A plugin editor embedded as a child X11 window of the host window.
    pub struct LinuxEmbed {
        connection: xcb::Connection,
        parent: x::Window,
        child: x::Window,
        visible: Cell<bool>,
    }

    impl LinuxEmbed {
        pub fn new(
            plugin: &Arc<Mutex<Plugin>>,
            parent: RawWindowHandle,
            rect: EditorRect,
        ) -> Result<Self> {
            let parent_id = x11_parent_id(parent)?;

            let (connection, screen_number) = xcb::Connection::connect(None)
                .map_err(|e| Error::Other(format!("Failed to connect to X server: {e}")))?;
            let visual = {
                let setup = connection.get_setup();
                let screen = setup
                    .roots()
                    .nth(screen_number as usize)
                    .ok_or_else(|| Error::Other("No X11 screen found".to_string()))?;
                screen.root_visual()
            };
            // `parent_id` is a live X11 window id from the host's RawWindowHandle.
            let parent_win: x::Window = x::Window::new(parent_id);
            let child = connection.generate_id();

            connection
                .send_and_check_request(&x::CreateWindow {
                    depth: x::COPY_FROM_PARENT as u8,
                    wid: child,
                    parent: parent_win,
                    x: rect.x as i16,
                    y: rect.y as i16,
                    width: (rect.width as u16).max(1),
                    height: (rect.height as u16).max(1),
                    border_width: 0,
                    class: x::WindowClass::InputOutput,
                    visual,
                    value_list: &[x::Cw::EventMask(x::EventMask::EXPOSURE)],
                })
                .map_err(|e| Error::Other(format!("Failed to create X11 child window: {e}")))?;
            connection.send_request(&x::MapWindow { window: child });
            let _ = connection.flush();

            let handle = crate::plugin::WindowHandle::from_x11(child.resource_id());
            if let Err(e) = plugin
                .lock()
                .map_err(|_| Error::Other("plugin lock poisoned".to_string()))?
                .open_editor(handle)
            {
                connection.send_request(&x::DestroyWindow { window: child });
                let _ = connection.flush();
                return Err(e);
            }

            Ok(Self {
                connection,
                parent: parent_win,
                child,
                visible: Cell::new(true),
            })
        }

        pub fn set_rect(&self, rect: EditorRect) {
            self.connection.send_request(&x::ConfigureWindow {
                window: self.child,
                value_list: &[
                    x::ConfigWindow::X(rect.x as i32),
                    x::ConfigWindow::Y(rect.y as i32),
                    x::ConfigWindow::Width((rect.width as u32).max(1)),
                    x::ConfigWindow::Height((rect.height as u32).max(1)),
                ],
            });
            let _ = self.connection.flush();
        }

        pub fn set_visible(&self, visible: bool) {
            if !visible && self.has_native_focus() {
                let _ = self.release_focus();
            }
            if visible {
                self.connection
                    .send_request(&x::MapWindow { window: self.child });
            } else {
                self.connection
                    .send_request(&x::UnmapWindow { window: self.child });
            }
            let _ = self.connection.flush();
            self.visible.set(visible);
        }

        pub fn is_visible(&self) -> bool {
            self.visible.get()
        }

        pub fn has_native_focus(&self) -> bool {
            let cookie = self.connection.send_request(&x::GetInputFocus {});
            let Ok(reply) = self.connection.wait_for_reply(cookie) else {
                return false;
            };
            let mut current = reply.focus();
            if current.resource_id() == 0 {
                return false;
            }
            for _ in 0..MAX_X11_ANCESTOR_DEPTH {
                if current == self.child {
                    return true;
                }
                let tree_cookie = self
                    .connection
                    .send_request(&x::QueryTree { window: current });
                let Ok(tree) = self.connection.wait_for_reply(tree_cookie) else {
                    return false;
                };
                let parent = tree.parent();
                if parent.resource_id() == 0 || parent == current {
                    return false;
                }
                current = parent;
            }
            false
        }

        pub fn focus(&self) -> bool {
            if !self.visible.get() {
                return false;
            }
            self.connection.send_request(&x::SetInputFocus {
                revert_to: x::InputFocus::Parent,
                focus: self.child,
                time: x::CURRENT_TIME,
            });
            let _ = self.connection.flush();
            true
        }

        pub fn release_focus(&self) -> bool {
            self.connection.send_request(&x::SetInputFocus {
                revert_to: x::InputFocus::Parent,
                focus: self.parent,
                time: x::CURRENT_TIME,
            });
            let _ = self.connection.flush();
            true
        }

        pub fn bring_to_front(&self) {
            self.connection.send_request(&x::ConfigureWindow {
                window: self.child,
                value_list: &[x::ConfigWindow::StackMode(x::StackMode::Above)],
            });
            let _ = self.connection.flush();
        }
    }

    impl Drop for LinuxEmbed {
        fn drop(&mut self) {
            if self.has_native_focus() {
                let _ = self.release_focus();
            }
            self.connection
                .send_request(&x::DestroyWindow { window: self.child });
            let _ = self.connection.flush();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use raw_window_handle::{WaylandWindowHandle, XcbWindowHandle};
        use std::num::NonZeroU32;
        use std::ptr::NonNull;

        #[test]
        fn accepts_x11_parent_without_touching_the_x_server() {
            let handle = XcbWindowHandle::new(NonZeroU32::new(73).unwrap());
            assert_eq!(x11_parent_id(RawWindowHandle::Xcb(handle)).unwrap(), 73);
        }

        #[test]
        fn rejects_wayland_surface_with_actionable_contract_error() {
            let surface = NonNull::<u8>::dangling().cast();
            let handle = WaylandWindowHandle::new(surface);
            let error = x11_parent_id(RawWindowHandle::Wayland(handle)).unwrap_err();
            assert!(error.to_string().contains("IWaylandHost/IWaylandFrame"));
            assert!(error.to_string().contains("RawWindowHandle"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: u32 = 0x04;
    const KEY_C: u32 = 0x06;
    const KEY_Q: u32 = 0x14;
    const KEY_S: u32 = 0x16;
    const KEY_SPACE: u32 = 0x2C;
    const KEY_BACKSPACE: u32 = 0x2A;
    const KEY_NOTE_C3: u32 = 60;
    const KEY_NOTE_E3: u32 = 64;

    const CTRL: EditorKeyModifiers = EditorKeyModifiers {
        ctrl: true,
        ..EditorKeyModifiers::NONE
    };
    const META: EditorKeyModifiers = EditorKeyModifiers {
        meta: true,
        ..EditorKeyModifiers::NONE
    };
    const SHIFT: EditorKeyModifiers = EditorKeyModifiers {
        shift: true,
        ..EditorKeyModifiers::NONE
    };
    const ALT: EditorKeyModifiers = EditorKeyModifiers {
        alt: true,
        ..EditorKeyModifiers::NONE
    };

    fn rect(width: f32, height: f32) -> EditorRect {
        EditorRect {
            x: 4.0,
            y: 8.0,
            width,
            height,
        }
    }

    #[test]
    fn rounds_the_requested_size_to_whole_pixels() {
        assert_eq!(validated_size(rect(799.4, 600.5)).unwrap(), (799, 601));
    }

    #[test]
    fn rejects_sizes_a_window_system_cannot_represent() {
        for bad in [
            rect(0.0, 600.0),
            rect(800.0, -1.0),
            rect(f32::NAN, 600.0),
            rect(800.0, f32::INFINITY),
        ] {
            assert!(
                validated_size(bad).is_err(),
                "{bad:?} should not reach the plugin"
            );
        }
    }

    #[test]
    fn rejects_a_non_finite_position_even_with_a_valid_size() {
        let mut bad = rect(800.0, 600.0);
        bad.x = f32::NAN;
        assert!(validated_size(bad).is_err());
    }

    #[cfg(feature = "egui-widgets")]
    #[test]
    fn egui_rect_converts_roundtrip_with_editor_rect() {
        let egui_rect = egui::Rect::from_min_size(egui::pos2(12.5, 24.0), egui::vec2(640.0, 480.0));
        let editor_rect = EditorRect::from(egui_rect);
        assert_eq!(
            editor_rect,
            EditorRect {
                x: 12.5,
                y: 24.0,
                width: 640.0,
                height: 480.0,
            }
        );
        assert_eq!(egui::Rect::from(editor_rect), egui_rect);
    }

    #[test]
    fn host_shortcuts_are_not_swallowed_while_editor_is_focused() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        assert!(ctrl.focus_editor().is_empty());
        assert_eq!(ctrl.owner(), KeyboardOwner::Editor);

        // Command/Ctrl/Alt combos stay with the host.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_S, META)),
            KeyRoute::Host
        );
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_C, CTRL)),
            KeyRoute::Host
        );
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_Q, ALT)),
            KeyRoute::Host
        );

        // Key-up returns to Host even if the modifier was released before the key itself.
        assert_eq!(ctrl.on_key_up(KEY_S), Some(KeyRoute::Host));
        assert_eq!(ctrl.on_key_up(KEY_C), Some(KeyRoute::Host));
        assert_eq!(ctrl.on_key_up(KEY_Q), Some(KeyRoute::Host));
        assert!(!ctrl.has_held_keys());
    }

    #[test]
    fn editor_receives_text_entry_keys_only_when_visible_and_focused() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);

        // Host owns keys by default.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );
        assert_eq!(ctrl.on_key_up(KEY_A), Some(KeyRoute::Host));

        // After focusing the editor, plain text entry (including Shift and editing keys) goes to
        // the editor.
        assert!(ctrl.focus_editor().is_empty());
        for event in [
            EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE),
            EditorKeyEvent::new(KEY_S, SHIFT),
            EditorKeyEvent::new(KEY_SPACE, EditorKeyModifiers::NONE),
            EditorKeyEvent::new(KEY_BACKSPACE, EditorKeyModifiers::NONE),
        ] {
            assert_eq!(ctrl.on_key_down(event), KeyRoute::Editor);
            assert_eq!(ctrl.on_key_up(event.code), Some(KeyRoute::Editor));
        }
    }

    #[test]
    fn editor_text_entry_policy_allows_edit_combos_except_reserved_host_shortcuts() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorTextEntry);
        ctrl.reserve_host_shortcut(KEY_Q, META);
        assert!(ctrl.is_host_shortcut_reserved(KEY_Q, META));
        assert!(ctrl.focus_editor().is_empty());

        // Copy combo goes to the editor's text box.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_C, META)),
            KeyRoute::Editor
        );
        assert_eq!(ctrl.on_key_up(KEY_C), Some(KeyRoute::Editor));

        // Reserved host quit shortcut is still preserved for the host.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_Q, META)),
            KeyRoute::Host
        );
        assert_eq!(ctrl.on_key_up(KEY_Q), Some(KeyRoute::Host));

        // Unreserving allows it to follow the policy again.
        assert!(ctrl.unreserve_host_shortcut(KEY_Q, META));
        assert!(!ctrl.unreserve_host_shortcut(KEY_Q, META));
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_Q, META)),
            KeyRoute::Editor
        );
        assert_eq!(ctrl.on_key_up(KEY_Q), Some(KeyRoute::Editor));
    }

    #[test]
    fn focus_transfer_emits_releases_for_held_keys_and_prevents_stuck_notes() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);

        // User holds two musical-typing notes on the host, then clicks into the editor.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_NOTE_C3, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_NOTE_E3, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );

        let releases = ctrl.focus_editor();
        assert_eq!(
            releases,
            vec![
                KeyRelease {
                    owner: KeyboardOwner::Host,
                    code: KEY_NOTE_C3,
                },
                KeyRelease {
                    owner: KeyboardOwner::Host,
                    code: KEY_NOTE_E3,
                },
            ]
        );
        assert!(!ctrl.has_held_keys());

        // Late OS key-ups after synthetic release must not be delivered as stray editor key-ups.
        assert_eq!(ctrl.on_key_up(KEY_NOTE_C3), None);
        assert_eq!(ctrl.on_key_up(KEY_NOTE_E3), None);

        // Now hold a key inside the editor and return focus to the host.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Editor
        );
        let editor_releases = ctrl.focus_host();
        assert_eq!(
            editor_releases,
            vec![KeyRelease {
                owner: KeyboardOwner::Editor,
                code: KEY_A,
            }]
        );
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);
        assert_eq!(ctrl.on_key_up(KEY_A), None);
    }

    #[test]
    fn hiding_editor_releases_focus_and_blocks_capture_until_shown_again() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        assert!(ctrl.focus_editor().is_empty());
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Editor
        );

        let releases = ctrl.set_visible(false);
        assert_eq!(
            releases,
            vec![KeyRelease {
                owner: KeyboardOwner::Editor,
                code: KEY_A,
            }]
        );
        assert!(!ctrl.is_visible());
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);

        // Hidden editor cannot reclaim focus via explicit call or native-focus sync.
        assert!(ctrl.focus_editor().is_empty());
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);
        assert!(ctrl.sync_focus(true).is_empty());
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);

        // Showing the editor does not steal focus until focus is explicitly granted or synced.
        assert!(ctrl.set_visible(true).is_empty());
        assert!(ctrl.is_visible());
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);
        assert!(ctrl.sync_focus(true).is_empty());
        assert_eq!(ctrl.owner(), KeyboardOwner::Editor);
    }

    #[test]
    fn auto_repeat_keeps_original_owner_without_duplicating_held_entries() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        assert!(ctrl.focus_editor().is_empty());

        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_S, META)),
            KeyRoute::Host
        );
        // Even if repeat arrives with cleared modifiers, it stays on Host and is tracked once.
        let repeat = EditorKeyEvent {
            code: KEY_S,
            modifiers: EditorKeyModifiers::NONE,
            is_repeat: true,
        };
        assert_eq!(ctrl.on_key_down(repeat), KeyRoute::Host);
        assert_eq!(ctrl.held_keys(), &[(KEY_S, KeyboardOwner::Host)]);
        assert_eq!(ctrl.on_key_up(KEY_S), Some(KeyRoute::Host));
        assert!(!ctrl.has_held_keys());
    }

    #[test]
    fn teardown_drains_all_held_keys_and_resets_state() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        assert!(ctrl.focus_editor().is_empty());

        // Mix one editor key and one host shortcut held simultaneously.
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Editor
        );
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_S, META)),
            KeyRoute::Host
        );

        let releases = ctrl.teardown();
        assert_eq!(
            releases,
            vec![
                KeyRelease {
                    owner: KeyboardOwner::Editor,
                    code: KEY_A,
                },
                KeyRelease {
                    owner: KeyboardOwner::Host,
                    code: KEY_S,
                },
            ]
        );
        assert!(!ctrl.has_held_keys());
        assert!(!ctrl.is_visible());
        assert_eq!(ctrl.owner(), KeyboardOwner::Host);
    }

    #[test]
    fn host_priority_policy_never_routes_keys_to_editor() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::HostPriority);
        assert!(ctrl.focus_editor().is_empty());
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );
        assert_eq!(ctrl.on_key_up(KEY_A), Some(KeyRoute::Host));
    }

    #[test]
    fn held_key_tracking_is_bounded() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        for code in 0..(MAX_HELD_KEYS as u32 + 32) {
            let _ = ctrl.on_key_down(EditorKeyEvent::new(code, EditorKeyModifiers::NONE));
        }
        assert_eq!(ctrl.held_keys().len(), MAX_HELD_KEYS);
        assert_eq!(ctrl.teardown().len(), MAX_HELD_KEYS);
    }

    #[test]
    fn auto_repeat_after_synthetic_release_does_not_rearm_held_key() {
        let mut ctrl = EditorFocusController::new(EditorFocusPolicy::EditorWhenFocused);
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );

        let releases = ctrl.focus_editor();
        assert_eq!(
            releases,
            vec![KeyRelease {
                owner: KeyboardOwner::Host,
                code: KEY_A,
            }]
        );
        assert!(!ctrl.has_held_keys());

        // OS auto-repeat while the user is still physically holding the key must NOT re-arm a
        // held-key obligation on the new owner.
        let _ = ctrl.on_key_down(EditorKeyEvent {
            code: KEY_A,
            modifiers: EditorKeyModifiers::NONE,
            is_repeat: true,
        });
        assert!(!ctrl.has_held_keys());
        assert!(ctrl.focus_host().is_empty());

        // Once key-up arrives, a fresh non-repeat press is tracked normally again.
        assert_eq!(ctrl.on_key_up(KEY_A), None);
        assert_eq!(
            ctrl.on_key_down(EditorKeyEvent::new(KEY_A, EditorKeyModifiers::NONE)),
            KeyRoute::Host
        );
        assert_eq!(ctrl.held_keys(), &[(KEY_A, KeyboardOwner::Host)]);
    }
}
