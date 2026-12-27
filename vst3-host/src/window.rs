//! Plugin window management
//!
//! This module provides platform-specific window creation and management
//! for VST3 plugin GUIs.

use crate::error::{Error, Result};
use crate::plugin::{ControlLink, Plugin};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use xcb::Xid;

#[cfg(target_os = "macos")]
use objc2::{rc::Retained, MainThreadMarker, MainThreadOnly};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSApplication, NSBackingStoreType, NSView, NSWindow, NSWindowStyleMask};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

#[cfg(target_os = "windows")]
use winapi::{
    shared::minwindef::{BOOL, DWORD, FARPROC, LPARAM, LRESULT, UINT, WPARAM},
    shared::windef::{HWND, RECT},
    um::libloaderapi::{GetModuleHandleW, GetProcAddress},
    um::winuser::{
        AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        LoadCursorW, PeekMessageW, RegisterClassExW, SetWindowPos, ShowWindow, UpdateWindow,
        CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, MSG, PM_REMOVE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOZORDER, SW_SHOW, WM_CLOSE, WM_DPICHANGED, WM_TIMER, WNDCLASSEXW,
        WS_OVERLAPPEDWINDOW,
    },
};

/// The size, in pixels, a native editor window opens at before the attached editor reports its
/// own, and keeps if the editor will not say.
const EDITOR_PLACEHOLDER_SIZE: (i32, i32) = (800, 600);

#[cfg(any(test, target_os = "windows"))]
fn dpi_scale_factor(dpi: u32) -> Option<f32> {
    (dpi > 0).then_some(dpi as f32 / 96.0)
}

/// Maximum number of `WM_TIMER` messages drained per [`PluginWindow::service_platform_events`]
/// call on Windows. Bounding the batch keeps plugin animations alive under continuous host repaint
/// without allowing a short-interval timer to spin the UI thread indefinitely.
#[cfg(any(test, target_os = "windows"))]
const MAX_WINDOWS_TIMERS_PER_SERVICE: usize = 16;

/// Platform-neutral mirror of Win32 `RECT` used to unit-test DPI chrome adjustment logic on all
/// targets.
#[cfg(any(test, target_os = "windows"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(any(test, target_os = "windows"))]
impl WindowRect {
    const fn from_client_size(width: i32, height: i32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    const fn dimensions(self) -> (i32, i32) {
        (
            self.right.saturating_sub(self.left),
            self.bottom.saturating_sub(self.top),
        )
    }
}

/// Compute outer window dimensions `(width, height)` for a client area of
/// `(client_width, client_height)`, preferring `adjust_for_dpi` when both a valid non-zero DPI
/// and the DPI-aware API are available, and falling back to `adjust_legacy` otherwise.
#[cfg(any(test, target_os = "windows"))]
fn compute_adjusted_window_size(
    client_width: i32,
    client_height: i32,
    dpi: Option<u32>,
    adjust_for_dpi: Option<impl FnOnce(&mut WindowRect, u32) -> bool>,
    adjust_legacy: impl FnOnce(&mut WindowRect) -> bool,
) -> (i32, i32) {
    let mut rect = WindowRect::from_client_size(client_width, client_height);
    let adjusted_with_dpi = match (dpi.filter(|&d| d > 0), adjust_for_dpi) {
        (Some(valid_dpi), Some(adjust)) => adjust(&mut rect, valid_dpi),
        _ => false,
    };
    if !adjusted_with_dpi {
        // Reset in case a failing DPI call mutated `rect` before returning failure.
        rect = WindowRect::from_client_size(client_width, client_height);
        let _ = adjust_legacy(&mut rect);
    }
    rect.dimensions()
}

/// Drain and dispatch at most `max_messages` items from `poll_next`.
#[cfg(any(test, target_os = "windows"))]
fn drain_bounded_batch<T>(
    max_messages: usize,
    mut poll_next: impl FnMut() -> Option<T>,
    mut dispatch: impl FnMut(T),
) -> usize {
    let mut dispatched = 0;
    while dispatched < max_messages {
        let Some(item) = poll_next() else {
            break;
        };
        dispatch(item);
        dispatched += 1;
    }
    dispatched
}

#[cfg(target_os = "windows")]
type AdjustWindowRectExForDpiFn =
    unsafe extern "system" fn(*mut RECT, DWORD, BOOL, DWORD, UINT) -> BOOL;

#[cfg(target_os = "windows")]
type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> UINT;

#[cfg(target_os = "windows")]
type GetDpiForSystemFn = unsafe extern "system" fn() -> UINT;

/// Dynamically resolve an optional export from `user32.dll`.
///
/// # Safety
///
/// Caller must ensure `F` matches the exact `extern "system"` ABI of the exported symbol `name`.
#[cfg(target_os = "windows")]
unsafe fn resolve_user32_proc<F: Copy>(name: &std::ffi::CStr) -> Option<F> {
    let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
    let module = GetModuleHandleW(user32.as_ptr());
    if module.is_null() {
        return None;
    }
    let sym = GetProcAddress(module, name.as_ptr());
    if sym.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy::<FARPROC, F>(&sym))
    }
}

#[cfg(target_os = "windows")]
fn resolve_adjust_window_rect_ex_for_dpi() -> Option<AdjustWindowRectExForDpiFn> {
    static PROC: std::sync::OnceLock<Option<AdjustWindowRectExForDpiFn>> =
        std::sync::OnceLock::new();
    *PROC.get_or_init(|| {
        // SAFETY: `user32.dll!AdjustWindowRectExForDpi` matches `AdjustWindowRectExForDpiFn`.
        unsafe { resolve_user32_proc(c"AdjustWindowRectExForDpi") }
    })
}

#[cfg(target_os = "windows")]
fn window_dpi(hwnd: HWND) -> Option<u32> {
    static PROC: std::sync::OnceLock<Option<GetDpiForWindowFn>> = std::sync::OnceLock::new();
    let func = *PROC.get_or_init(|| {
        // SAFETY: `user32.dll!GetDpiForWindow` matches `GetDpiForWindowFn`.
        unsafe { resolve_user32_proc(c"GetDpiForWindow") }
    });
    let dpi = func.map(|f| unsafe { f(hwnd) }).unwrap_or(0);
    (dpi > 0).then_some(dpi)
}

#[cfg(target_os = "windows")]
fn system_dpi() -> Option<u32> {
    static PROC: std::sync::OnceLock<Option<GetDpiForSystemFn>> = std::sync::OnceLock::new();
    let func = *PROC.get_or_init(|| {
        // SAFETY: `user32.dll!GetDpiForSystem` matches `GetDpiForSystemFn`.
        unsafe { resolve_user32_proc(c"GetDpiForSystem") }
    });
    let dpi = func.map(|f| unsafe { f() }).unwrap_or(0);
    (dpi > 0).then_some(dpi)
}

/// Compute the outer window frame size for a client area of `width x height` at `dpi`, using
/// `AdjustWindowRectExForDpi` when available on the host OS and gracefully falling back to
/// `AdjustWindowRectEx` on older Windows releases.
#[cfg(target_os = "windows")]
fn adjust_window_size_for_dpi(
    width: i32,
    height: i32,
    style: DWORD,
    ex_style: DWORD,
    dpi: Option<u32>,
) -> (i32, i32) {
    let dpi_proc = resolve_adjust_window_rect_ex_for_dpi();
    compute_adjusted_window_size(
        width,
        height,
        dpi,
        dpi_proc.map(|adjust_for_dpi| {
            move |rect: &mut WindowRect, valid_dpi: u32| {
                let mut win_rect = RECT {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                };
                // SAFETY: `win_rect` is a valid stack `RECT` and `adjust_for_dpi` was resolved
                // from `user32.dll!AdjustWindowRectExForDpi`.
                let ok =
                    unsafe { adjust_for_dpi(&mut win_rect, style, 0, ex_style, valid_dpi) != 0 };
                if ok {
                    rect.left = win_rect.left;
                    rect.top = win_rect.top;
                    rect.right = win_rect.right;
                    rect.bottom = win_rect.bottom;
                }
                ok
            }
        }),
        |rect| {
            let mut win_rect = RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
            // SAFETY: `win_rect` is a valid stack `RECT`.
            let ok = unsafe { AdjustWindowRectEx(&mut win_rect, style, 0, ex_style) != 0 };
            if ok {
                rect.left = win_rect.left;
                rect.top = win_rect.top;
                rect.right = win_rect.right;
                rect.bottom = win_rect.bottom;
            }
            ok
        },
    )
}

/// Editor windows whose window procedure has seen `WM_CLOSE`, keyed by `HWND` (as `usize`,
/// since `HWND` is a raw pointer and not `Send`).
///
/// `DefWindowProcW` answers `WM_CLOSE` by destroying the window, which would leave the plugin's
/// `IPlugView` attached to a freed `HWND`. [`plugin_window_proc`] records the request here
/// instead, so the host can tear the editor down in the right order.
#[cfg(target_os = "windows")]
fn close_requests() -> &'static Mutex<std::collections::HashSet<usize>> {
    static REQUESTS: std::sync::OnceLock<Mutex<std::collections::HashSet<usize>>> =
        std::sync::OnceLock::new();
    REQUESTS.get_or_init(Mutex::default)
}

/// Latest pending DPI for each editor window. The window procedure cannot call into the plugin:
/// `setContentScaleFactor` may synchronously enter arbitrary plugin/UI code, while callers often
/// hold the plugin mutex when Windows dispatches a message. The procedure records only the
/// newest DPI and [`PluginWindow::service_platform_events`] applies it after the callback returns.
#[cfg(target_os = "windows")]
fn dpi_changes() -> &'static Mutex<std::collections::HashMap<usize, u32>> {
    static CHANGES: std::sync::OnceLock<Mutex<std::collections::HashMap<usize, u32>>> =
        std::sync::OnceLock::new();
    CHANGES.get_or_init(Mutex::default)
}

#[cfg(target_os = "windows")]
fn dpi_from_wparam(wparam: WPARAM) -> Option<u32> {
    // WM_DPICHANGED packs the new X DPI into LOWORD and Y DPI into HIWORD. VST3 has one content
    // scale, and Windows normally reports both equally, so use X as Microsoft recommends.
    let dpi = (wparam & 0xffff) as u32;
    (dpi > 0).then_some(dpi)
}

/// Window procedure for plugin editor windows: record control-plane work and defer plugin calls
/// until after Windows returns from the callback.
///
/// # Safety
///
/// Called by the OS with the arguments of a window procedure; all it does with them is forward
/// them to `DefWindowProcW`.
#[cfg(target_os = "windows")]
unsafe extern "system" fn plugin_window_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLOSE {
        if let Ok(mut requests) = close_requests().lock() {
            requests.insert(hwnd as usize);
        }
        return 0;
    }
    if msg == WM_DPICHANGED {
        // The suggested rectangle is valid only for this callback and must be applied
        // synchronously. Do that before taking any host mutex: SetWindowPos may dispatch more
        // window messages reentrantly.
        if let Some(suggested) = (lparam as *const RECT).as_ref() {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if let Some(dpi) = dpi_from_wparam(wparam) {
            if let Ok(mut changes) = dpi_changes().lock() {
                changes.insert(hwnd as usize, dpi);
            }
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// An X11 window (connection + window id) backing a plugin editor on Linux.
///
/// Ported from the khremeviuc1004 fork's XCB implementation.
#[cfg(target_os = "linux")]
struct XcbWindowState {
    connection: xcb::Connection,
    window: xcb::x::Window,
    wm_protocols: xcb::x::Atom,
    wm_delete_window: xcb::x::Atom,
    /// `_XEMBED`: the `ClientMessage` type every XEmbed protocol message is sent as.
    xembed: xcb::x::Atom,
    /// `_XEMBED_INFO`: the property an XEmbed client publishes its protocol version and its
    /// flags (notably `XEMBED_MAPPED`) in.
    xembed_info: xcb::x::Atom,
    /// The plugin's embedded client window, or `0` while it has none. The plugin creates it as
    /// a child of `window`, either inside `attached()` or later.
    client: AtomicU32,
    close_requested: AtomicBool,
}

/// XEmbed opcodes and flags this host uses. XEmbed 0.5, which
/// `kPlatformTypeX11EmbedWindowID` requires the parent window to support.
#[cfg(target_os = "linux")]
mod xembed {
    /// Tells the client its window was embedded rather than reparented by a window manager.
    pub const EMBEDDED_NOTIFY: u32 = 0;
    pub const WINDOW_ACTIVATE: u32 = 1;
    pub const WINDOW_DEACTIVATE: u32 = 2;
    pub const FOCUS_IN: u32 = 4;
    pub const FOCUS_OUT: u32 = 5;
    /// `XEMBED_FOCUS_CURRENT`: focus the client without moving within it.
    pub const FOCUS_CURRENT: u32 = 0;
    /// `_XEMBED_INFO` flag: the client wants its window mapped.
    pub const MAPPED: u32 = 1 << 0;
    /// The highest protocol version this host implements (XEmbed 0.5 defines version 0);
    /// the version actually used is the lower of this and the client's.
    pub const VERSION: u32 = 0;
}

/// Whether an X11 `FocusIn` / `FocusOut` event on the embedder window represents a real
/// top-level focus transition that should be forwarded as XEmbed activation/focus messages.
///
/// Per the XEmbed 0.5 specification, `NotifyInferior` (focus moving between the embedder and its
/// embedded child) and `NotifyGrab` / `NotifyUngrab` (temporary pointer/keyboard grabs such as
/// popup menus) must NOT trigger `XEMBED_FOCUS_OUT` / `XEMBED_WINDOW_DEACTIVATE`.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn should_forward_xembed_focus(is_inferior: bool, is_grab_or_ungrab: bool) -> bool {
    !is_inferior && !is_grab_or_ungrab
}

/// Whether a child window reported by `CreateNotify` / `ReparentNotify` should be adopted as the
/// active XEmbed client. Only adopts when no client is currently tracked so secondary transient
/// children (tooltips, popups, GL overlays) do not overwrite the primary editor window.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn should_adopt_xembed_child(current_client: u32, candidate_window: u32) -> bool {
    current_client == 0 && candidate_window != 0
}

/// Whether the embedder should map a client given its `_XEMBED_INFO` `(version, flags)`.
///
/// A client that publishes no `_XEMBED_INFO` at all is not speaking XEmbed, so map it
/// unconditionally - a plugin that simply creates a window and expects it shown still works.
#[cfg(target_os = "linux")]
fn should_map_for_xembed_info(info: Option<(u32, u32)>) -> bool {
    !matches!(info, Some((_, flags)) if flags & xembed::MAPPED == 0)
}

/// The XEmbed protocol version to report in `XEMBED_EMBEDDED_NOTIFY`: the lower of the host's
/// supported version and the client's published version.
#[cfg(target_os = "linux")]
fn negotiated_xembed_version(info: Option<(u32, u32)>, host_version: u32) -> u32 {
    info.map_or(host_version, |(client_version, _)| {
        client_version.min(host_version)
    })
}

/// The client's `_XEMBED_INFO` as `(version, flags)`, or `None` when it publishes none - which
/// means the plugin is not speaking XEmbed.
#[cfg(target_os = "linux")]
fn read_xembed_info(state: &XcbWindowState, client: xcb::x::Window) -> Option<(u32, u32)> {
    let reply = state
        .connection
        .wait_for_reply(state.connection.send_request(&xcb::x::GetProperty {
            delete: false,
            window: client,
            property: state.xembed_info,
            r#type: xcb::x::ATOM_ANY,
            long_offset: 0,
            long_length: 2,
        }))
        .ok()?;
    if reply.r#type() == xcb::x::ATOM_NONE || reply.format() != 32 {
        return None;
    }
    let values = reply.value::<u32>();
    (values.len() >= 2).then(|| (values[0], values[1]))
}

/// Queue one checked XEmbed message to `client`. Per the spec it goes to the client with no event
/// mask and no propagation. Checked cookies let the caller absorb `BadWindow` if a transient
/// plugin child disappears mid-handshake, keeping `poll_for_event()` free of protocol errors.
#[cfg(target_os = "linux")]
fn send_xembed_checked(
    state: &XcbWindowState,
    client: xcb::x::Window,
    opcode: u32,
    detail: u32,
    data1: u32,
    data2: u32,
) -> xcb::VoidCookieChecked {
    state.connection.send_request_checked(&xcb::x::SendEvent {
        propagate: false,
        destination: xcb::x::SendEventDest::Window(client),
        event_mask: xcb::x::EventMask::NO_EVENT,
        event: &xcb::x::ClientMessageEvent::new(
            client,
            state.xembed,
            xcb::x::ClientMessageData::Data32([xcb::x::CURRENT_TIME, opcode, detail, data1, data2]),
        ),
    })
}

/// Queue a checked map or unmap for `client` matching `info`'s `XEMBED_MAPPED` flag.
#[cfg(target_os = "linux")]
fn queue_xembed_mapped_checked(
    state: &XcbWindowState,
    client: xcb::x::Window,
    info: Option<(u32, u32)>,
) -> xcb::VoidCookieChecked {
    if should_map_for_xembed_info(info) {
        state
            .connection
            .send_request_checked(&xcb::x::MapWindow { window: client })
    } else {
        state
            .connection
            .send_request_checked(&xcb::x::UnmapWindow { window: client })
    }
}

/// Map or unmap the client to match its `XEMBED_MAPPED` flag.
///
/// XEmbed makes this the embedder's job, not the client's: "The embedder must track the flags
/// field by selecting for PropertyNotify events on the client and map and unmap the client
/// appropriately." A client that publishes no `_XEMBED_INFO` at all is not speaking XEmbed, so
/// map it unconditionally - a plugin that simply creates a window and expects it shown still
/// works.
#[cfg(target_os = "linux")]
fn apply_xembed_mapped(state: &XcbWindowState, client: xcb::x::Window) {
    let info = read_xembed_info(state, client);
    let cookie = queue_xembed_mapped_checked(state, client, info);
    let _ = state.connection.flush();
    let _ = state.connection.check_request(cookie);
}

/// Run the XEmbed embedder handshake for a client window the plugin created under `window`, and
/// remember it. Idempotent: adopting the same client twice re-sends the handshake, which is
/// what the protocol expects of a re-embed.
#[cfg(target_os = "linux")]
fn adopt_xembed_client(state: &XcbWindowState, client: xcb::x::Window) {
    use xcb::Xid;

    // The spec requires the embedder to follow the client's `_XEMBED_INFO` flags, so watch the
    // property before reading it. Selecting a mask on another client's window sets only *our*
    // mask for it, so the plugin's own event selection is untouched. Checking this request first
    // lets us bail cleanly if a transient child window was already destroyed before we saw its
    // `CreateNotify`, avoiding stray `BadWindow` errors in `poll_for_event()`.
    if state
        .connection
        .send_and_check_request(&xcb::x::ChangeWindowAttributes {
            window: client,
            value_list: &[xcb::x::Cw::EventMask(
                xcb::x::EventMask::PROPERTY_CHANGE | xcb::x::EventMask::STRUCTURE_NOTIFY,
            )],
        })
        .is_err()
    {
        return;
    }
    state.client.store(client.resource_id(), Ordering::Release);

    let info = read_xembed_info(state, client);
    let version = negotiated_xembed_version(info, xembed::VERSION);
    let cookies = [
        send_xembed_checked(
            state,
            client,
            xembed::EMBEDDED_NOTIFY,
            0,
            state.window.resource_id(),
            version,
        ),
        queue_xembed_mapped_checked(state, client, info),
        // Without these the editor draws but never takes keyboard input.
        send_xembed_checked(state, client, xembed::WINDOW_ACTIVATE, 0, 0, 0),
        send_xembed_checked(state, client, xembed::FOCUS_IN, xembed::FOCUS_CURRENT, 0, 0),
    ];
    let _ = state.connection.flush();
    for cookie in cookies {
        let _ = state.connection.check_request(cookie);
    }
}

#[cfg(target_os = "linux")]
fn is_wm_delete_window_event(
    event: &xcb::Event,
    window: xcb::x::Window,
    wm_protocols: xcb::x::Atom,
    wm_delete_window: xcb::x::Atom,
) -> bool {
    let xcb::Event::X(xcb::x::Event::ClientMessage(event)) = event else {
        return false;
    };
    let xcb::x::ClientMessageData::Data32([protocol, ..]) = event.data() else {
        return false;
    };
    event.window() == window
        && event.r#type() == wm_protocols
        && protocol == wm_delete_window.resource_id()
}

/// A plugin window that manages the native window and plugin editor lifecycle
pub struct PluginWindow {
    plugin: Arc<Mutex<Plugin>>,
    /// The plugin's control link and name, through which the editor opens, is serviced and
    /// closes without the `Plugin`'s lock, except that Windows opens it under the lock; `None`
    /// takes the lock instead.
    link: Option<(ControlLink, String)>,
    #[cfg(target_os = "macos")]
    native_window: Option<Retained<NSWindow>>,
    /// The view the plugin attached its editor into. Kept so a plugin-initiated resize can
    /// grow the container along with the window.
    #[cfg(target_os = "macos")]
    container_view: Option<Retained<NSView>>,
    #[cfg(target_os = "windows")]
    native_window: Option<HWND>,
    #[cfg(target_os = "linux")]
    native_window: Option<XcbWindowState>,
    #[cfg(target_os = "android")]
    native_window: Option<()>,
}

impl PluginWindow {
    /// Create a new plugin window for the given plugin
    pub fn new(plugin: Arc<Mutex<Plugin>>) -> Self {
        Self::with_link(plugin, None)
    }

    /// A window for `plugin` whose editor goes through `link`, its [`ControlLink`], and is
    /// titled with the plugin's `name`, so on macOS and Linux no call the window makes takes
    /// the `Plugin`'s lock, and an audio thread holding that lock never waits on the editor, nor
    /// the editor on it. On Windows, [`Self::open`] still takes the lock while it opens the
    /// editor; servicing and closing the window do not. `None` is [`Self::new`].
    pub fn with_link(plugin: Arc<Mutex<Plugin>>, link: Option<(ControlLink, String)>) -> Self {
        Self {
            plugin,
            link,
            #[cfg(any(
                target_os = "macos",
                target_os = "windows",
                target_os = "linux",
                target_os = "android"
            ))]
            native_window: None,
            #[cfg(target_os = "macos")]
            container_view: None,
        }
    }

    /// Open the plugin window
    pub fn open(&mut self) -> Result<()> {
        // Check if plugin has editor
        let has_editor = match &self.link {
            Some((link, _)) => link.has_editor(),
            None => self
                .plugin
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .has_editor(),
        };
        if !has_editor {
            return Err(Error::Other(
                "Plugin does not have a GUI editor".to_string(),
            ));
        }

        // Close existing window if any. Keyed on the handle rather than `is_open()`, which also
        // reports `false` for a window the user already dismissed — that one still needs closing.
        if self.native_window.is_some() {
            self.close();
        }

        // Get plugin info for window title
        let plugin_name = match &self.link {
            Some((_, name)) => name.clone(),
            None => self
                .plugin
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .info()
                .name
                .clone(),
        };

        // The native window opens at a placeholder size and is fitted to the editor from the
        // editor's own view: on macOS also just before it is attached, when it can tell its
        // size, and everywhere once it is attached. Asking for the size before the view is built
        // would make the plugin build a second, throwaway view under the plugin lock, and the
        // audio thread waits out every view build.
        let (width, height) = EDITOR_PLACEHOLDER_SIZE;

        // Create native window
        #[cfg(target_os = "macos")]
        {
            // AppKit objects must be created on the main thread.
            let mtm = MainThreadMarker::new().ok_or_else(|| {
                Error::Other("plugin editor window must be opened on the main thread".to_string())
            })?;

            let frame = NSRect::new(
                NSPoint::new(100.0, 100.0),
                NSSize::new(width as f64, height as f64),
            );
            let style = NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable;

            // SAFETY: standard AppKit window/view construction on the main thread.
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    frame,
                    style,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };

            // Programmatic NSWindows default to `releasedWhenClosed = YES`; closing one would
            // then release it while our `Retained<NSWindow>` also releases on drop — a
            // double-free that crashes on close. We own the lifetime, so opt out.
            // SAFETY: standard AppKit setter on the main thread.
            unsafe { window.setReleasedWhenClosed(false) };

            let title = NSString::from_str(&format!("{} - VST3", plugin_name));
            window.setTitle(&title);

            // A container view, sized to the editor, that the plugin attaches its view into.
            let container_frame = NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(width as f64, height as f64),
            );
            let container_view = NSView::initWithFrame(NSView::alloc(mtm), container_frame);
            if let Some(content_view) = window.contentView() {
                content_view.addSubview(&container_view);
            }

            // Hand the plugin the container NSView to embed its editor in.
            // SAFETY: `container_view` is a live NSView this `PluginWindow` keeps alive (via
            // the retained window it was added to) for as long as the editor is attached —
            // `close()` detaches the editor before dropping the window.
            let window_handle = unsafe {
                crate::plugin::WindowHandle::from_nsview(
                    Retained::as_ptr(&container_view) as *mut std::ffi::c_void
                )
            };
            // Fit the container to the size the view reports before it is attached: JUCE 6.0 and
            // older place their view from the container's height at attach time, and land offset
            // when it shrinks after. A view with no size until it is attached keeps the
            // placeholder until it is fitted below.
            let fit = |(width, height): (i32, i32)| {
                log::debug!("fitting the editor window to {width}x{height} before attach");
                let size = NSSize::new(width as f64, height as f64);
                container_view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), size));
                window.setContentSize(size);
            };
            let (width, height) = self.attach(window_handle, fit)?.unwrap_or((width, height));

            // Match the window to the editor size, then show and center it.
            let size = NSSize::new(width as f64, height as f64);
            container_view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), size));
            window.setContentSize(size);
            window.makeKeyAndOrderFront(None);
            window.center();

            self.native_window = Some(window);
            self.container_view = Some(container_view);
        }

        #[cfg(target_os = "windows")]
        {
            unsafe {
                use std::mem;
                use std::ptr;

                // Register window class if not already registered
                let class_name = "VST3PluginWindow\0".encode_utf16().collect::<Vec<u16>>();
                let mut wc: WNDCLASSEXW = mem::zeroed();
                wc.cbSize = mem::size_of::<WNDCLASSEXW>() as UINT;
                wc.style = CS_HREDRAW | CS_VREDRAW;
                wc.lpfnWndProc = Some(plugin_window_proc);
                wc.hInstance = GetModuleHandleW(ptr::null());
                wc.hCursor = LoadCursorW(ptr::null_mut(), IDC_ARROW);
                wc.lpszClassName = class_name.as_ptr();

                // Try to register, ignore if already registered
                RegisterClassExW(&wc);

                // Create window
                let window_title = format!("{} - VST3\0", plugin_name);
                let window_name = window_title.encode_utf16().collect::<Vec<u16>>();

                // Calculate initial window size including DPI-aware nonclient chrome.
                let (window_width, window_height) =
                    adjust_window_size_for_dpi(width, height, WS_OVERLAPPEDWINDOW, 0, system_dpi());

                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    window_name.as_ptr(),
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    window_width,
                    window_height,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    GetModuleHandleW(ptr::null()),
                    ptr::null_mut(),
                );

                if hwnd.is_null() {
                    return Err(Error::Other("Failed to create native window".to_string()));
                }
                let hwnd_key = hwnd as usize;
                // Clear any stale entries in case Windows reused an HWND slot.
                close_requests()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&hwnd_key);
                dpi_changes()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&hwnd_key);

                // Try to open plugin editor.
                // SAFETY: `hwnd` was just created above and null-checked; it is destroyed only
                // after the editor is detached (in `close()`, or the error arm below).
                let window_handle =
                    crate::plugin::WindowHandle::from_hwnd(hwnd as *mut std::ffi::c_void);
                let mut plugin = self.plugin.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(scale_factor) = window_dpi(hwnd).and_then(dpi_scale_factor) {
                    if let Err(error) = plugin.set_editor_scale_factor(scale_factor) {
                        drop(plugin);
                        DestroyWindow(hwnd);
                        close_requests()
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&hwnd_key);
                        dpi_changes()
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&hwnd_key);
                        return Err(error);
                    }
                }
                match plugin.open_editor(window_handle) {
                    Ok(()) => {
                        let size = plugin.get_editor_size();
                        drop(plugin);
                        self.native_window = Some(hwnd);
                        // Re-apply DPI-aware chrome sizing against `hwnd`'s actual monitor DPI
                        // before showing, even if `get_editor_size()` fell back to the placeholder.
                        let (target_width, target_height) = size.unwrap_or((width, height));
                        self.resize_native_window(target_width, target_height);
                        ShowWindow(hwnd, SW_SHOW);
                        UpdateWindow(hwnd);
                    }
                    Err(e) => {
                        drop(plugin);
                        DestroyWindow(hwnd);
                        close_requests()
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&hwnd_key);
                        dpi_changes()
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&hwnd_key);
                        return Err(e);
                    }
                }
            }
        }

        #[cfg(target_os = "linux")]
        {
            // Create an X11 window via XCB and embed the plugin editor into it using the
            // VST3 X11EmbedWindowID platform type (handled in plugin_impl::open_editor).
            let (connection, screen_number) = xcb::Connection::connect(None)
                .map_err(|e| Error::Other(format!("Failed to connect to X server: {e}")))?;
            let wm_protocols_request = connection.send_request(&xcb::x::InternAtom {
                only_if_exists: false,
                name: b"WM_PROTOCOLS",
            });
            let wm_delete_window_request = connection.send_request(&xcb::x::InternAtom {
                only_if_exists: false,
                name: b"WM_DELETE_WINDOW",
            });
            let xembed_request = connection.send_request(&xcb::x::InternAtom {
                only_if_exists: false,
                name: b"_XEMBED",
            });
            let xembed_info_request = connection.send_request(&xcb::x::InternAtom {
                only_if_exists: false,
                name: b"_XEMBED_INFO",
            });
            let wm_protocols = connection
                .wait_for_reply(wm_protocols_request)
                .map_err(|e| Error::Other(format!("Failed to intern WM_PROTOCOLS: {e}")))?
                .atom();
            let wm_delete_window = connection
                .wait_for_reply(wm_delete_window_request)
                .map_err(|e| Error::Other(format!("Failed to intern WM_DELETE_WINDOW: {e}")))?
                .atom();
            let xembed = connection
                .wait_for_reply(xembed_request)
                .map_err(|e| Error::Other(format!("Failed to intern _XEMBED: {e}")))?
                .atom();
            let xembed_info = connection
                .wait_for_reply(xembed_info_request)
                .map_err(|e| Error::Other(format!("Failed to intern _XEMBED_INFO: {e}")))?
                .atom();
            let setup = connection.get_setup();
            let screen = setup
                .roots()
                .nth(screen_number as usize)
                .ok_or_else(|| Error::Other("No X11 screen found".to_string()))?;
            let window = connection.generate_id();

            connection
                .send_and_check_request(&xcb::x::CreateWindow {
                    depth: xcb::x::COPY_FROM_PARENT as u8,
                    wid: window,
                    parent: screen.root(),
                    x: 0,
                    y: 0,
                    width: width as u16,
                    height: height as u16,
                    border_width: 0,
                    class: xcb::x::WindowClass::InputOutput,
                    visual: screen.root_visual(),
                    value_list: &[
                        xcb::x::Cw::BackPixel(screen.white_pixel()),
                        // SUBSTRUCTURE_NOTIFY delivers `CreateNotify`/`ReparentNotify` for the
                        // window the plugin places inside this one, whether during `attached()`
                        // or asynchronously later, which is how the embedder finds its client.
                        // FOCUS_CHANGE lets us forward XEmbed activation/focus to the client.
                        xcb::x::Cw::EventMask(
                            xcb::x::EventMask::EXPOSURE
                                | xcb::x::EventMask::KEY_PRESS
                                | xcb::x::EventMask::FOCUS_CHANGE
                                | xcb::x::EventMask::SUBSTRUCTURE_NOTIFY,
                        ),
                    ],
                })
                .map_err(|e| Error::Other(format!("Failed to create X11 window: {e}")))?;

            // Window title.
            let title = format!("{} - VST3", plugin_name);
            connection.send_request(&xcb::x::ChangeProperty {
                mode: xcb::x::PropMode::Replace,
                window,
                property: xcb::x::ATOM_WM_NAME,
                r#type: xcb::x::ATOM_STRING,
                data: title.as_bytes(),
            });

            // ICCCM window managers may terminate a client that has no way to handle the
            // title-bar close button. Request a ClientMessage instead, so callers can detect the
            // request and detach the plugin before this parent window is destroyed.
            connection
                .send_and_check_request(&xcb::x::ChangeProperty {
                    mode: xcb::x::PropMode::Replace,
                    window,
                    property: wm_protocols,
                    r#type: xcb::x::ATOM_ATOM,
                    data: &[wm_delete_window],
                })
                .map_err(|e| Error::Other(format!("Failed to enable X11 window close: {e}")))?;

            // Attach the plugin editor to the unmapped window's X11 id, fit the window to it,
            // and only then map it, so it first shows at the editor's size and not the
            // placeholder's, as the macOS and Windows arms do.
            let _ = connection.flush();

            let handle = crate::plugin::WindowHandle::from_x11(window.resource_id());
            let size = self.attach(handle, |_| {})?;

            self.native_window = Some(XcbWindowState {
                connection,
                window,
                wm_protocols,
                wm_delete_window,
                xembed,
                xembed_info,
                client: AtomicU32::new(0),
                close_requested: AtomicBool::new(false),
            });
            if let Ok((width, height)) = size {
                self.resize_native_window(width, height);
            }
            if let Some(state) = self.native_window.as_ref() {
                state.connection.send_request(&xcb::x::MapWindow { window });
                let _ = state.connection.flush();
                // A plugin that created its window inside `attached()` already has a queued
                // `CreateNotify`, which the next service call would pick up. Adopt it here
                // instead, so the editor is embedded in the frame the window first appears in
                // rather than one frame later. A plugin that creates its window later is
                // adopted from that event; see `service_native_window_events`.
                self.adopt_existing_xembed_client();
            }
        }

        #[cfg(target_os = "android")]
        {
            return Err(Error::Other(
                "PluginWindow::open() is not supported on Android".to_string(),
            ));
        }

        Ok(())
    }

    /// Pump the editor's window-level traffic that has to cross into the plugin.
    ///
    /// **Call this from your UI event loop, once per frame, while the window is open.** Four
    /// things depend on it:
    ///
    /// - **Plugin-initiated resizes.** A resizable editor (VSTGUI zoom, a "big view" toggle)
    ///   asks the host to resize through `IPlugFrame::resizeView`. This applies the request to
    ///   the native window, so the editor is not clipped by a window that never grew.
    /// - **Windows DPI changes.** `WM_DPICHANGED` applies its suggested native rectangle
    ///   immediately in the window procedure and queues the new content scale for here; making
    ///   the COM call outside the window procedure prevents reentrant deadlocks on the plugin
    ///   mutex.
    /// - **Windows editor timers.** Continuous host repaint keeps `WM_PAINT` pending at higher
    ///   priority than `WM_TIMER` on Win32, which can starve plugin animations. Servicing drains a
    ///   bounded batch of `WM_TIMER` messages for the editor window (and its child HWNDs) without
    ///   holding the `Plugin` lock.
    /// - **Linux/X11 title-bar closes and XEmbed.** `WM_DELETE_WINDOW` arrives in the XCB event
    ///   queue; this records the request so [`Self::closed_by_user`] can report it without letting
    ///   the window manager destroy the plugin's parent window first. It also handles XEmbed
    ///   adoption for plugin child windows created or reparented asynchronously after `attached()`,
    ///   maps/unmaps them to match `_XEMBED_INFO` (`XEMBED_MAPPED`), and forwards focus changes.
    ///
    /// Deliberately non-blocking for plugin work: if the plugin mutex is held elsewhere (the
    /// audio callback holds it per block), pending plugin work is picked up on the next call.
    /// Native event processing, including Linux/X11 close requests, remains independent of that
    /// mutex and still runs.
    ///
    /// [`Self::is_open`] and [`Self::closed_by_user`] never enter plugin code, so they are safe
    /// to call while holding the plugin lock. On Linux/X11 they also perform this same
    /// non-blocking native event poll, allowing existing callers to observe a close request even
    /// if they have not yet added a separate event-service call.
    pub fn service_platform_events(&self) -> Result<()> {
        if self.native_window.is_none() {
            return Ok(());
        }
        self.service_native_window_events()?;
        if let Some((link, _)) = &self.link {
            let scale_result = self
                .take_pending_scale_factor()
                .map(|factor| link.set_editor_scale_factor(factor));
            if let Some((width, height)) = link.take_editor_resize_request() {
                self.resize_native_window(width, height);
            }
            return match scale_result {
                Some(Err(error)) => Err(error),
                _ => Ok(()),
            };
        }
        let Some(mut plugin) = self.try_lock_plugin() else {
            return Ok(());
        };

        let scale_result = self
            .take_pending_scale_factor()
            .map(|factor| plugin.set_editor_scale_factor(factor));
        let resize = plugin.take_editor_resize_request();

        // Released before touching the native window: on Windows, resizing it may synchronously
        // dispatch window messages back into host code that wants this same lock.
        drop(plugin);

        if let Some((width, height)) = resize {
            self.resize_native_window(width, height);
        }
        match scale_result {
            Some(Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    /// Attach the editor to `handle` and return the size it opened at: the plugin's own error
    /// when it does not attach, the size query's when only that fails. `fit` is called with the
    /// size the view reports before it is attached, when it reports a usable one.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn attach(
        &self,
        handle: crate::plugin::WindowHandle,
        fit: impl FnOnce((i32, i32)),
    ) -> Result<Result<(i32, i32)>> {
        match &self.link {
            Some((link, _)) => {
                link.open_editor_fitting(handle, fit)?;
                Ok(link
                    .editor_size()
                    .unwrap_or_else(|| Err(Error::Other("the editor closed".to_string()))))
            }
            None => {
                let mut plugin = self.plugin.lock().unwrap_or_else(|p| p.into_inner());
                // An in-process plugin opens through its link, under the lock as ever, so the
                // window is fitted before the view is attached; an isolated one has no link.
                match plugin.control_link() {
                    Some(link) => link.open_editor_fitting(handle, fit)?,
                    None => plugin.open_editor(handle)?,
                }
                Ok(plugin.get_editor_size())
            }
        }
    }

    /// Take the plugin lock without blocking, recovering a lock poisoned by an unrelated panic
    /// (a poisoned mutex is permanent, and treating it as failure would stop servicing the
    /// editor for the rest of the session).
    fn try_lock_plugin(&self) -> Option<std::sync::MutexGuard<'_, Plugin>> {
        match self.plugin.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Adopt a client window the plugin created inside `attached()`, if there is one. One
    /// `QueryTree` round trip, once per open - not a poll.
    #[cfg(target_os = "linux")]
    fn adopt_existing_xembed_client(&self) {
        let Some(state) = self.native_window.as_ref() else {
            return;
        };
        let Ok(tree) = state
            .connection
            .wait_for_reply(state.connection.send_request(&xcb::x::QueryTree {
                window: state.window,
            }))
        else {
            return;
        };
        // One XEmbed parent holds one client; VST3 gives the plugin exactly one view here.
        if let Some(&client) = tree.children().first() {
            adopt_xembed_client(state, client);
        }
    }

    /// Read native events that the operating system delivers directly to the editor window.
    /// This stays separate from plugin servicing: it does not enter plugin code or take the
    /// plugin mutex, so a close request can be observed while audio is processing a block.
    #[cfg(target_os = "linux")]
    fn service_native_window_events(&self) -> Result<()> {
        let Some(state) = self.native_window.as_ref() else {
            return Ok(());
        };
        while let Some(event) = state
            .connection
            .poll_for_event()
            .map_err(|e| Error::Other(format!("Failed to poll X11 window events: {e}")))?
        {
            if is_wm_delete_window_event(
                &event,
                state.window,
                state.wm_protocols,
                state.wm_delete_window,
            ) {
                state.close_requested.store(true, Ordering::Release);
                continue;
            }
            self.handle_xembed_event(state, &event);
        }
        Ok(())
    }

    /// Keep the XEmbed side of the editor window in step: adopt the client the plugin creates or
    /// reparents into us, follow its `XEMBED_MAPPED` flag, forward focus transitions, and forget
    /// it when it goes away.
    #[cfg(target_os = "linux")]
    fn handle_xembed_event(&self, state: &XcbWindowState, event: &xcb::Event) {
        use xcb::{Xid, XidNew};

        let client = state.client.load(Ordering::Acquire);
        match event {
            // The plugin created its window inside ours, possibly long after `attached()`
            // returned. Only adopt when no primary client is currently tracked so transient
            // secondary child windows (tooltips, GL overlays) cannot clobber the main editor.
            xcb::Event::X(xcb::x::Event::CreateNotify(event)) if event.parent() == state.window => {
                if should_adopt_xembed_child(client, event.window().resource_id()) {
                    adopt_xembed_client(state, event.window());
                }
            }
            // Toolkits that create their window under root and reparent it into ours emit
            // `ReparentNotify` instead of `CreateNotify`.
            xcb::Event::X(xcb::x::Event::ReparentNotify(event))
                if event.parent() == state.window =>
            {
                if should_adopt_xembed_child(client, event.window().resource_id()) {
                    adopt_xembed_client(state, event.window());
                }
            }
            xcb::Event::X(xcb::x::Event::ReparentNotify(event))
                if client != 0 && event.window().resource_id() == client =>
            {
                state.client.store(0, Ordering::Release);
                self.adopt_existing_xembed_client();
            }
            // XEmbed requires the embedder to track the flags field and map or unmap the
            // client accordingly.
            xcb::Event::X(xcb::x::Event::PropertyNotify(event))
                if client != 0
                    && event.atom() == state.xembed_info
                    && event.window().resource_id() == client =>
            {
                apply_xembed_mapped(state, event.window());
            }
            xcb::Event::X(xcb::x::Event::DestroyNotify(event))
                if client != 0 && event.window().resource_id() == client =>
            {
                state.client.store(0, Ordering::Release);
                self.adopt_existing_xembed_client();
            }
            xcb::Event::X(xcb::x::Event::FocusIn(event))
                if client != 0
                    && event.event() == state.window
                    && should_forward_xembed_focus(
                        event.detail() == xcb::x::NotifyDetail::Inferior,
                        matches!(
                            event.mode(),
                            xcb::x::NotifyMode::Grab | xcb::x::NotifyMode::Ungrab
                        ),
                    ) =>
            {
                let target = xcb::x::Window::new(client);
                let c1 = send_xembed_checked(state, target, xembed::WINDOW_ACTIVATE, 0, 0, 0);
                let c2 = send_xembed_checked(
                    state,
                    target,
                    xembed::FOCUS_IN,
                    xembed::FOCUS_CURRENT,
                    0,
                    0,
                );
                let _ = state.connection.flush();
                let _ = state.connection.check_request(c1);
                let _ = state.connection.check_request(c2);
            }
            xcb::Event::X(xcb::x::Event::FocusOut(event))
                if client != 0
                    && event.event() == state.window
                    && should_forward_xembed_focus(
                        event.detail() == xcb::x::NotifyDetail::Inferior,
                        matches!(
                            event.mode(),
                            xcb::x::NotifyMode::Grab | xcb::x::NotifyMode::Ungrab
                        ),
                    ) =>
            {
                let target = xcb::x::Window::new(client);
                let c1 = send_xembed_checked(state, target, xembed::FOCUS_OUT, 0, 0, 0);
                let c2 = send_xembed_checked(state, target, xembed::WINDOW_DEACTIVATE, 0, 0, 0);
                let _ = state.connection.flush();
                let _ = state.connection.check_request(c1);
                let _ = state.connection.check_request(c2);
            }
            _ => {}
        }
    }

    /// Drain a bounded batch of `WM_TIMER` messages targeting this editor window (and any child
    /// HWNDs created by the plugin) so continuous host repaint cannot starve editor animations.
    ///
    /// Runs before `service_platform_events` acquires the `Plugin` lock, so timer callbacks never
    /// execute with the audio/plugin lock held.
    #[cfg(target_os = "windows")]
    fn service_native_window_events(&self) -> Result<()> {
        let Some(hwnd) = self.native_window else {
            return Ok(());
        };
        let _dispatched = drain_bounded_batch(
            MAX_WINDOWS_TIMERS_PER_SERVICE,
            || {
                // SAFETY: `hwnd` is a live window owned by the UI thread; `PeekMessageW` with a
                // non-null `hwnd` scopes retrieval to `hwnd` and its child windows (`IsChild`),
                // leaving unrelated host windows untouched.
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    (PeekMessageW(&mut msg, hwnd, WM_TIMER, WM_TIMER, PM_REMOVE) != 0)
                        .then_some(msg)
                }
            },
            |msg| {
                // SAFETY: `msg` was just removed from the thread message queue by `PeekMessageW`
                // and no `Plugin` mutex is held across dispatch.
                unsafe {
                    DispatchMessageW(&msg);
                }
            },
        );
        Ok(())
    }

    /// Other platform event sources are either delivered by their window procedure or have no
    /// window-level events that affect the editor lifecycle.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    fn service_native_window_events(&self) -> Result<()> {
        Ok(())
    }

    /// The newest DPI the window procedure recorded for this window, as a VST3 content scale.
    #[cfg(target_os = "windows")]
    fn take_pending_scale_factor(&self) -> Option<f32> {
        let hwnd = self.native_window?;
        dpi_changes()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&(hwnd as usize))
            .and_then(dpi_scale_factor)
    }

    /// Only Windows reports DPI changes through the window procedure.
    #[cfg(not(target_os = "windows"))]
    fn take_pending_scale_factor(&self) -> Option<f32> {
        None
    }

    /// Resize the native window so it fits an editor of `width` x `height` pixels.
    ///
    /// The plugin has already resized its own view (the host answered `resizeView` with
    /// `onSize`); this catches the window up.
    fn resize_native_window(&self, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        log::debug!("editor asked the host to resize its window to {width}x{height}");

        #[cfg(target_os = "macos")]
        {
            let Some(window) = self.native_window.as_ref() else {
                return;
            };
            let size = NSSize::new(width as f64, height as f64);
            if let Some(container) = self.container_view.as_ref() {
                container.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), size));
            }
            window.setContentSize(size);
        }

        #[cfg(target_os = "windows")]
        {
            let Some(hwnd) = self.native_window else {
                return;
            };
            // The plugin sizes its *client* area; grow the frame by the window's DPI-aware chrome,
            // the same way `open()` sizes the window to the editor in the first place.
            let (window_width, window_height) =
                adjust_window_size_for_dpi(width, height, WS_OVERLAPPEDWINDOW, 0, window_dpi(hwnd));
            // SAFETY: `hwnd` is live and owned by this `PluginWindow` until `close()`.
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    window_width,
                    window_height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        #[cfg(target_os = "linux")]
        {
            let Some(state) = self.native_window.as_ref() else {
                return;
            };
            state.connection.send_request(&xcb::x::ConfigureWindow {
                window: state.window,
                value_list: &[
                    xcb::x::ConfigWindow::Width(width as u32),
                    xcb::x::ConfigWindow::Height(height as u32),
                ],
            });
            let _ = state.connection.flush();
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let _ = (width, height);
    }

    /// Close the plugin window
    pub fn close(&mut self) {
        // Detach the plugin editor first — it must never outlive the window it is embedded in.
        // A poisoned lock (an earlier panic on the audio thread) is recovered rather than
        // skipped, exactly as every other lock site here does: skipping it would destroy the
        // native window with the plugin's view still attached to it.
        let _ = match &self.link {
            Some((link, _)) => link.close_editor(),
            None => self
                .plugin
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .close_editor(),
        };

        // Then close the native window
        #[cfg(target_os = "macos")]
        {
            self.container_view = None;
            if let Some(window) = self.native_window.take() {
                window.close();
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Some(hwnd) = self.native_window.take() {
                if let Ok(mut requests) = close_requests().lock() {
                    requests.remove(&(hwnd as usize));
                }
                if let Ok(mut changes) = dpi_changes().lock() {
                    changes.remove(&(hwnd as usize));
                }
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
        }

        #[cfg(target_os = "linux")]
        {
            if let Some(state) = self.native_window.take() {
                state.connection.send_request(&xcb::x::UnmapWindow {
                    window: state.window,
                });
                state.connection.send_request(&xcb::x::DestroyWindow {
                    window: state.window,
                });
                let _ = state.connection.flush();
            }
        }

        #[cfg(target_os = "android")]
        {
            let _ = self.native_window.take();
        }
    }

    /// Check if the window is currently open.
    ///
    /// Reports `false` once the user has dismissed the window themselves, even though the
    /// handle is still around — see [`Self::closed_by_user`].
    ///
    /// Reads native window state only: it never takes the plugin lock, so it is safe to call
    /// while holding it. Pair it with [`Self::service_platform_events`], which does the work
    /// that has to reach the plugin.
    pub fn is_open(&self) -> bool {
        self.native_window.is_some() && !self.native_window_dismissed()
    }

    /// Whether the user closed the window themselves, through its title-bar close button.
    ///
    /// A host that tracks "the editor is open" in its own UI should poll this each frame. When
    /// it reports `true`, drop or [`close`](Self::close) the window to detach the editor before
    /// destroying its native parent.
    ///
    /// Never enters plugin code or takes the plugin lock. On Linux/X11 this performs a
    /// non-blocking XCB event poll before reading the recorded close state.
    pub fn closed_by_user(&self) -> bool {
        self.native_window_dismissed()
    }

    /// Platform probe behind [`Self::closed_by_user`].
    #[cfg(target_os = "macos")]
    fn native_window_dismissed(&self) -> bool {
        let Some(window) = self.native_window.as_ref() else {
            return false;
        };
        // A closed window is ordered out — but so is a miniaturized one, and so is every window
        // of a hidden application. Neither of those means the user dismissed the editor.
        if window.isVisible() || window.isMiniaturized() {
            return false;
        }
        match MainThreadMarker::new() {
            Some(mtm) => !NSApplication::sharedApplication(mtm).isHidden(),
            // AppKit state can only be read from the main thread; assume the window still stands.
            None => false,
        }
    }

    /// Platform probe behind [`Self::closed_by_user`].
    #[cfg(target_os = "windows")]
    fn native_window_dismissed(&self) -> bool {
        let Some(hwnd) = self.native_window else {
            return false;
        };
        close_requests()
            .lock()
            .is_ok_and(|requests| requests.contains(&(hwnd as usize)))
    }

    /// Platform probe behind [`Self::closed_by_user`]. It non-blockingly drains the XCB queue and
    /// records the `WM_DELETE_WINDOW` ClientMessage a window manager sends.
    #[cfg(target_os = "linux")]
    fn native_window_dismissed(&self) -> bool {
        if let Err(error) = self.service_native_window_events() {
            log::debug!("could not poll X11 editor window events: {error}");
        }
        self.native_window
            .as_ref()
            .is_some_and(|state| state.close_requested.load(Ordering::Acquire))
    }

    /// Other supported editor-window backends have no host-created close affordance to observe.
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    fn native_window_dismissed(&self) -> bool {
        false
    }
}

impl Drop for PluginWindow {
    fn drop(&mut self) {
        self.close();
    }
}

/// Builder for creating plugin windows with egui integration
#[cfg(feature = "egui-widgets")]
pub struct PluginWindowBuilder {
    plugin: Arc<Mutex<Plugin>>,
}

#[cfg(feature = "egui-widgets")]
impl PluginWindowBuilder {
    /// Create a new builder for the given plugin
    pub fn new(plugin: Arc<Mutex<Plugin>>) -> Self {
        Self { plugin }
    }

    /// Build and open a standalone plugin window
    pub fn open_standalone(&self) -> Result<PluginWindow> {
        let mut window = PluginWindow::new(self.plugin.clone());
        window.open()?;
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_adjusted_window_size, dpi_scale_factor, drain_bounded_batch, WindowRect,
        MAX_WINDOWS_TIMERS_PER_SERVICE,
    };
    use std::collections::VecDeque;

    #[test]
    fn windows_dpi_converts_to_vst_content_scale() {
        assert_eq!(dpi_scale_factor(0), None);
        assert_eq!(dpi_scale_factor(96), Some(1.0));
        assert_eq!(dpi_scale_factor(120), Some(1.25));
        assert_eq!(dpi_scale_factor(144), Some(1.5));
        assert_eq!(dpi_scale_factor(192), Some(2.0));
    }

    #[test]
    fn dpi_aware_chrome_adjustment_scales_nonclient_insets_when_available() {
        let mut legacy_called = false;
        let adjust_for_dpi = |rect: &mut WindowRect, dpi: u32| -> bool {
            let border = (8 * dpi / 96) as i32;
            let title = (31 * dpi / 96) as i32;
            rect.left -= border;
            rect.top -= title;
            rect.right += border;
            rect.bottom += border;
            true
        };

        let at_96 = compute_adjusted_window_size(800, 600, Some(96), Some(adjust_for_dpi), |_| {
            legacy_called = true;
            true
        });
        let at_192 =
            compute_adjusted_window_size(800, 600, Some(192), Some(adjust_for_dpi), |_| {
                legacy_called = true;
                true
            });

        assert!(!legacy_called);
        assert_eq!(at_96, (816, 639));
        assert_eq!(at_192, (832, 678));
    }

    #[test]
    fn chrome_adjustment_falls_back_when_dpi_api_or_dpi_is_unavailable() {
        let legacy = |rect: &mut WindowRect| -> bool {
            rect.left -= 8;
            rect.top -= 31;
            rect.right += 8;
            rect.bottom += 8;
            true
        };

        // Older Windows without AdjustWindowRectExForDpi export.
        let no_api = compute_adjusted_window_size(
            800,
            600,
            Some(144),
            None::<fn(&mut WindowRect, u32) -> bool>,
            legacy,
        );
        assert_eq!(no_api, (816, 639));

        // Zero or absent DPI must not invoke the DPI-aware path.
        let mut dpi_called = false;
        let zero_dpi = compute_adjusted_window_size(
            800,
            600,
            Some(0),
            Some(|_: &mut WindowRect, _| {
                dpi_called = true;
                true
            }),
            legacy,
        );
        let none_dpi = compute_adjusted_window_size(
            800,
            600,
            None,
            Some(|_: &mut WindowRect, _| {
                dpi_called = true;
                true
            }),
            legacy,
        );
        assert!(!dpi_called);
        assert_eq!(zero_dpi, (816, 639));
        assert_eq!(none_dpi, (816, 639));
    }

    #[test]
    fn failing_dpi_adjustment_resets_rect_before_legacy_fallback() {
        let size = compute_adjusted_window_size(
            500,
            400,
            Some(144),
            Some(|rect: &mut WindowRect, _| {
                // Simulate a partial mutation before returning failure.
                rect.left = -999;
                rect.right = 999;
                false
            }),
            |rect| {
                assert_eq!(*rect, WindowRect::from_client_size(500, 400));
                rect.left -= 4;
                rect.top -= 20;
                rect.right += 4;
                rect.bottom += 4;
                true
            },
        );
        assert_eq!(size, (508, 424));

        // If both APIs fail, client dimensions are preserved cleanly.
        let fallback_client = compute_adjusted_window_size(
            500,
            400,
            Some(144),
            Some(|_: &mut WindowRect, _| false),
            |_| false,
        );
        assert_eq!(fallback_client, (500, 400));
    }

    #[test]
    fn bounded_timer_batch_drains_up_to_limit_in_fifo_order() {
        let mut queue: VecDeque<u32> = (0..(MAX_WINDOWS_TIMERS_PER_SERVICE as u32 + 5)).collect();
        let mut seen = Vec::new();

        let first_pass = drain_bounded_batch(
            MAX_WINDOWS_TIMERS_PER_SERVICE,
            || queue.pop_front(),
            |id| seen.push(id),
        );
        assert_eq!(first_pass, MAX_WINDOWS_TIMERS_PER_SERVICE);
        assert_eq!(
            seen,
            (0..MAX_WINDOWS_TIMERS_PER_SERVICE as u32).collect::<Vec<_>>()
        );
        assert_eq!(queue.len(), 5);

        let second_pass = drain_bounded_batch(
            MAX_WINDOWS_TIMERS_PER_SERVICE,
            || queue.pop_front(),
            |id| seen.push(id),
        );
        assert_eq!(second_pass, 5);
        assert!(queue.is_empty());

        let empty_pass = drain_bounded_batch(
            MAX_WINDOWS_TIMERS_PER_SERVICE,
            || queue.pop_front(),
            |id| seen.push(id),
        );
        assert_eq!(empty_pass, 0);

        let mut untouched = VecDeque::from([42u32]);
        assert_eq!(drain_bounded_batch(0, || untouched.pop_front(), |_| {}), 0);
        assert_eq!(untouched.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_delete_message_must_target_this_window_and_protocol() {
        use xcb::{Xid, XidNew};

        let window = xcb::x::Window::new(1);
        let other_window = xcb::x::Window::new(2);
        let wm_protocols = xcb::x::Atom::new(3);
        let wm_delete_window = xcb::x::Atom::new(4);
        let close = xcb::Event::X(xcb::x::Event::ClientMessage(
            xcb::x::ClientMessageEvent::new(
                window,
                wm_protocols,
                xcb::x::ClientMessageData::Data32([wm_delete_window.resource_id(), 0, 0, 0, 0]),
            ),
        ));

        assert!(super::is_wm_delete_window_event(
            &close,
            window,
            wm_protocols,
            wm_delete_window
        ));
        assert!(!super::is_wm_delete_window_event(
            &close,
            other_window,
            wm_protocols,
            wm_delete_window
        ));
        assert!(!super::is_wm_delete_window_event(
            &close,
            window,
            xcb::x::Atom::new(5),
            wm_delete_window
        ));
        let wrong_payload = xcb::Event::X(xcb::x::Event::ClientMessage(
            xcb::x::ClientMessageEvent::new(
                window,
                wm_protocols,
                xcb::x::ClientMessageData::Data32([5, 0, 0, 0, 0]),
            ),
        ));
        assert!(!super::is_wm_delete_window_event(
            &wrong_payload,
            window,
            wm_protocols,
            wm_delete_window
        ));
        let wrong_format = xcb::Event::X(xcb::x::Event::ClientMessage(
            xcb::x::ClientMessageEvent::new(
                window,
                wm_protocols,
                xcb::x::ClientMessageData::Data16([0; 10]),
            ),
        ));
        assert!(!super::is_wm_delete_window_event(
            &wrong_format,
            window,
            wm_protocols,
            wm_delete_window
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xembed_mapping_and_version_follow_spec() {
        // Non-XEmbed clients publish no `_XEMBED_INFO` and must still be mapped.
        assert!(super::should_map_for_xembed_info(None));
        assert_eq!(
            super::negotiated_xembed_version(None, super::xembed::VERSION),
            super::xembed::VERSION
        );

        // XEmbed clients control visibility via `XEMBED_MAPPED` (bit 0).
        assert!(!super::should_map_for_xembed_info(Some((0, 0))));
        assert!(super::should_map_for_xembed_info(Some((
            0,
            super::xembed::MAPPED
        ))));
        assert!(!super::should_map_for_xembed_info(Some((0, 1 << 1))));

        // Negotiated version is the lower of client's and host's.
        assert_eq!(
            super::negotiated_xembed_version(Some((0, 1)), super::xembed::VERSION),
            0
        );
        assert_eq!(
            super::negotiated_xembed_version(Some((5, 1)), super::xembed::VERSION),
            super::xembed::VERSION
        );
        assert_eq!(super::negotiated_xembed_version(Some((0, 1)), 2), 0);
        assert_eq!(super::negotiated_xembed_version(Some((3, 1)), 2), 2);
    }

    #[test]
    fn xembed_focus_filter_and_secondary_child_guard() {
        // Real focus transitions are forwarded; Inferior and Grab/Ungrab transitions are not.
        assert!(super::should_forward_xembed_focus(false, false));
        assert!(!super::should_forward_xembed_focus(true, false));
        assert!(!super::should_forward_xembed_focus(false, true));
        assert!(!super::should_forward_xembed_focus(true, true));

        // Only adopt when no primary client is tracked.
        assert!(super::should_adopt_xembed_child(0, 42));
        assert!(!super::should_adopt_xembed_child(0, 0));
        assert!(!super::should_adopt_xembed_child(42, 42));
        assert!(!super::should_adopt_xembed_child(42, 99));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wm_dpi_wparam_uses_horizontal_dpi() {
        let packed = (192usize << 16) | 144;
        assert_eq!(super::dpi_from_wparam(packed), Some(144));
        assert_eq!(super::dpi_from_wparam(0), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_adjust_window_size_adds_nonclient_chrome_and_scales_with_dpi() {
        use winapi::um::winuser::WS_OVERLAPPEDWINDOW;

        let (w96, h96) =
            super::adjust_window_size_for_dpi(800, 600, WS_OVERLAPPEDWINDOW, 0, Some(96));
        assert!(w96 >= 800 && h96 >= 600);

        let (w192, h192) =
            super::adjust_window_size_for_dpi(800, 600, WS_OVERLAPPEDWINDOW, 0, Some(192));
        assert!(w192 >= 800 && h192 >= 600);
        if super::resolve_adjust_window_rect_ex_for_dpi().is_some() {
            assert!(
                w192 >= w96 && h192 >= h96,
                "192 DPI chrome ({w192}x{h192}) should be at least 96 DPI chrome ({w96}x{h96})"
            );
        }
    }
}
