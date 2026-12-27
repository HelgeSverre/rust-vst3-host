//! Smoke check for the native plugin-editor path: load a plugin, open its editor in a real OS
//! window, service it for a few frames, then close it. On Linux/X11 it also sends the same
//! `WM_DELETE_WINDOW` message a title-bar close button uses. Prints what it did and exits `0`
//! on success, `1` on failure — so it can be wired into CI or a `just` recipe as a pass/fail
//! gate.
//!
//! ```bash
//! cargo run -p vst3-host --example editor_smoke                       # test_plugins/Dexed.vst3
//! cargo run -p vst3-host --example editor_smoke -- /path/to/Some.vst3
//! cargo run -p vst3-host --example editor_smoke -- --link         # through the plugin's ControlLink
//! RUST_LOG=vst3_host=debug cargo run -p vst3-host --example editor_smoke  # incl. resize traffic
//! ```
//!
//! With `--link` on macOS and Linux, another thread holds the `Plugin`'s lock across every
//! window call, so a call that falls back to the lock blocks and a watchdog fails the run
//! ("window blocked on the Plugin lock"). The run prints its `(via control link)` line only once
//! the editor opened, ran and closed that way.
//!
//! Against the in-repo `TestSynth.vst3` it does more than survive: that plugin's view publishes
//! what it saw during the handshake as read-only parameters, so this run *asserts* the host
//! attached the view, offered it a content scale, and answered its `IPlugFrame::resizeView`
//! request with an `onSize` of exactly that size — the half of the editor protocol no
//! binary-only plugin lets a test observe. Against any other plugin those checks are skipped and
//! the run is the survival smoke test it has always been.
//!
//! This exists next to `tests/editor_open_tests.rs` because the same check as a `#[test]` needs
//! the harness to hand it the process main thread — AppKit refuses to create an `NSWindow`
//! anywhere else, and libtest always runs test functions on a spawned thread, `--test-threads=1`
//! included. An example binary owns `main`, so the constraint is met by construction; the test
//! runs this binary.

use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use vst3_host::prelude::*;

/// Frames of host servicing to run while the editor is up, at roughly 60 Hz.
const FRAMES: u32 = 30;

// TestSynth's editor instrumentation. Ids and encodings are defined (and documented) in
// `test-plugin/src/lib.rs` under "Editor and state instrumentation"; every scale is a power of
// two, so decoding is exact.
const EDITOR_ATTACHED_PARAM_ID: u32 = 1000;
const EDITOR_WIDTH_PARAM_ID: u32 = 1001;
const EDITOR_HEIGHT_PARAM_ID: u32 = 1002;
const EDITOR_SCALE_PARAM_ID: u32 = 1003;
/// Each probe's id together with the exact title the plugin publishes it under.
const EDITOR_PROBES: [(u32, &str); 4] = [
    (EDITOR_ATTACHED_PARAM_ID, "Editor Attached"),
    (EDITOR_WIDTH_PARAM_ID, "Editor Width"),
    (EDITOR_HEIGHT_PARAM_ID, "Editor Height"),
    (EDITOR_SCALE_PARAM_ID, "Editor Scale"),
];
const EDITOR_SIZE_SCALE: f64 = 4096.0;
const EDITOR_SCALE_SCALE: f64 = 8.0;
/// The size TestSynth's view asks the host for, once, right after it is attached.
const EDITOR_SELF_RESIZE: (i32, i32) = (560, 400);

/// What an instrumented plugin's view recorded during the handshake.
struct EditorInstrumentation {
    attached: bool,
    last_on_size: (i32, i32),
    /// The content scale factor the host offered, or `0.0` if it never did.
    scale: f32,
}

fn main() {
    env_logger::init();
    std::process::exit(match run() {
        Ok(()) => {
            println!("EDITOR SMOKE OK");
            0
        }
        Err(message) => {
            eprintln!("EDITOR SMOKE FAILED: {message}");
            1
        }
    });
}

fn run() -> Result<(), String> {
    let mut path = None;
    let mut through_link = false;
    for arg in std::env::args().skip(1) {
        if arg == "--link" {
            through_link = true;
        } else {
            path = Some(arg);
        }
    }
    let path = path.unwrap_or_else(default_plugin_path);
    println!("=== editor smoke: {path} ===");
    if !std::path::Path::new(&path).exists() {
        return Err(format!("plugin not found at {path}"));
    }

    let mut host = Vst3Host::builder()
        .sample_rate(48000.0)
        .block_size(512)
        .build()
        .map_err(|e| format!("build host: {e}"))?;
    let plugin = host
        .load_plugin(&path)
        .map_err(|e| format!("load {path}: {e}"))?;
    println!("load: {}", plugin.info().name);
    #[cfg(target_os = "linux")]
    let window_title = format!("{} - VST3", plugin.info().name);

    if !plugin.has_editor() {
        return Err("plugin reports no editor, nothing to smoke-test".to_string());
    }
    let size = plugin.get_editor_size();
    println!(
        "editor: reported size {size:?}, resizable={}",
        plugin.editor_can_resize()
    );

    // The link and the name its window is titled with, taken before the plugin goes behind its
    // lock: the window then opens, services and closes the editor without taking that lock.
    let link = through_link
        .then(|| {
            plugin
                .control_link()
                .map(|link| (link, plugin.info().name.clone()))
                .ok_or_else(|| "the plugin has no control link".to_string())
        })
        .transpose()?;
    // Kept to service the open editor through the link too, as the window does.
    let control = link.as_ref().map(|(link, _)| link.clone());
    let plugin = Arc::new(Mutex::new(plugin));
    let mut window = PluginWindow::with_link(plugin.clone(), link);
    // Through the link, no window call takes the Plugin's lock on macOS or Linux. Another thread
    // holds it across them, as an audio thread holds it across a block, so a call that falls back
    // to the lock blocks and the watchdog fails the run.
    let held = hold_lock_elsewhere(through_link, &plugin);
    window.open().map_err(|e| format!("open editor: {e}"))?;
    if !window.is_open() {
        return Err("editor reported closed right after open()".to_string());
    }
    let editor_open = match &control {
        Some(link) => link.editor_size().is_some(),
        None => plugin
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_editor_open(),
    };
    if !editor_open {
        return Err("the plugin does not see the editor the window opened".to_string());
    }
    println!("open: editor window is up");

    for _ in 0..FRAMES {
        window
            .service_platform_events()
            .map_err(|e| format!("service editor window: {e}"))?;
        match &control {
            Some(link) => link.service_run_loop(),
            None => plugin
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .service_run_loop(),
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    if !window.is_open() {
        return Err("editor window went away while it was being serviced".to_string());
    }
    println!("service: survived {FRAMES} frames");

    // Released for the checks that read the Plugin itself, which no window call does: the probes
    // are the plugin's parameters, and the X11 close check takes the lock on purpose.
    drop(held);
    check_instrumentation(&plugin.lock().unwrap_or_else(|p| p.into_inner()))?;

    #[cfg(target_os = "linux")]
    verify_x11_xembed_lifecycle(&window, &window_title)?;

    #[cfg(target_os = "linux")]
    verify_x11_title_bar_close(&mut window, &plugin, &window_title)?;

    let held = hold_lock_elsewhere(through_link, &plugin);
    window.close();
    if window.is_open() {
        return Err("window still open after close()".to_string());
    }
    let link_ran = held.is_some();
    drop(held);
    if plugin
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_editor_open()
    {
        return Err("the Plugin still sees an open editor after close()".to_string());
    }
    println!("close: editor detached and window destroyed");
    if link_ran {
        println!(
            "link: opened, serviced and closed the editor (via control link) while another \
             thread held the Plugin lock"
        );
    } else if through_link {
        println!(
            "link: serviced and closed the editor (via control link); Windows opens it under \
             the Plugin lock"
        );
    }
    Ok(())
}

/// How long a window call may wait while another thread holds the `Plugin`'s lock before the
/// run counts it as blocked on that lock.
const LOCK_WATCHDOG: Duration = Duration::from_secs(20);

/// The `Plugin`'s lock, held on another thread until this is dropped.
struct LockHeldElsewhere {
    release: Option<mpsc::Sender<()>>,
    holder: Option<std::thread::JoinHandle<()>>,
}

/// Hold the `Plugin`'s lock on another thread, for a run through the link on a platform whose
/// window never takes it; `None` otherwise, since Windows opens a linked editor under the lock.
/// The holder is the watchdog: still holding the lock after [`LOCK_WATCHDOG`], it takes the
/// window to be blocked on it and ends the run with exit code 1.
fn hold_lock_elsewhere(
    through_link: bool,
    plugin: &Arc<Mutex<Plugin>>,
) -> Option<LockHeldElsewhere> {
    if !through_link || !cfg!(any(target_os = "macos", target_os = "linux")) {
        return None;
    }
    let (held, is_held) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let plugin = Arc::clone(plugin);
    let holder = std::thread::spawn(move || {
        let _guard = plugin.lock().unwrap_or_else(|p| p.into_inner());
        let _ = held.send(());
        if let Err(mpsc::RecvTimeoutError::Timeout) = released.recv_timeout(LOCK_WATCHDOG) {
            eprintln!("EDITOR SMOKE FAILED: window blocked on the Plugin lock");
            std::process::exit(1);
        }
    });
    let _ = is_held.recv();
    Some(LockHeldElsewhere {
        release: Some(release),
        holder: Some(holder),
    })
}

impl Drop for LockHeldElsewhere {
    fn drop(&mut self) {
        // Dropping the sender wakes the holder, which then releases the lock.
        drop(self.release.take());
        if let Some(holder) = self.holder.take() {
            let _ = holder.join();
        }
    }
}

/// Exercise the host's Linux/X11 XEmbed embedder path against the live X server:
/// 1. An asynchronously created non-XEmbed child is mapped and receives the XEmbed handshake.
/// 2. An asynchronously created XEmbed child starts unmapped when `XEMBED_MAPPED` is 0, maps
///    when `_XEMBED_INFO` sets `XEMBED_MAPPED`, and unmaps when it clears it again.
/// 3. A window created under root and reparented into the host window is adopted and mapped.
/// 4. A transient child destroyed before the host services events does not break event polling.
#[cfg(target_os = "linux")]
fn verify_x11_xembed_lifecycle(plugin_window: &PluginWindow, title: &str) -> Result<(), String> {
    use xcb::Xid;

    const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
    const XEMBED_WINDOW_ACTIVATE: u32 = 1;
    const XEMBED_FOCUS_IN: u32 = 4;
    const XEMBED_MAPPED: u32 = 1 << 0;

    let (conn, screen_number) = xcb::Connection::connect(None)
        .map_err(|error| format!("connect X11 XEmbed-test client: {error}"))?;
    let xembed_atom = intern_x11_atom(&conn, b"_XEMBED")?;
    let xembed_info_atom = intern_x11_atom(&conn, b"_XEMBED_INFO")?;
    let screen = conn
        .get_setup()
        .roots()
        .nth(screen_number as usize)
        .ok_or_else(|| "find X11 screen for XEmbed test".to_string())?;
    let root = screen.root();
    let visual = screen.root_visual();
    let host_window = find_x11_window_by_title(&conn, root, title)?;

    let create_child = |parent: xcb::x::Window| -> Result<xcb::x::Window, String> {
        let wid = conn.generate_id();
        conn.send_and_check_request(&xcb::x::CreateWindow {
            depth: xcb::x::COPY_FROM_PARENT as u8,
            wid,
            parent,
            x: 0,
            y: 0,
            width: 320,
            height: 200,
            border_width: 0,
            class: xcb::x::WindowClass::InputOutput,
            visual,
            value_list: &[],
        })
        .map_err(|error| format!("create fake plugin child window: {error}"))?;
        Ok(wid)
    };
    let set_xembed_info =
        |window: xcb::x::Window, version: u32, flags: u32| -> Result<(), String> {
            conn.send_and_check_request(&xcb::x::ChangeProperty {
                mode: xcb::x::PropMode::Replace,
                window,
                property: xembed_info_atom,
                r#type: xembed_info_atom,
                data: &[version, flags],
            })
            .map_err(|error| format!("set _XEMBED_INFO: {error}"))
        };
    let map_state = |window: xcb::x::Window| -> Result<xcb::x::MapState, String> {
        conn.wait_for_reply(conn.send_request(&xcb::x::GetWindowAttributes { window }))
            .map(|attrs| attrs.map_state())
            .map_err(|error| format!("query child map state: {error}"))
    };
    let drain_xembed_opcodes = |target: xcb::x::Window| -> Result<Vec<(u32, u32, u32)>, String> {
        let mut opcodes = Vec::new();
        while let Some(event) = conn
            .poll_for_event()
            .map_err(|error| format!("poll fake plugin events: {error}"))?
        {
            if let xcb::Event::X(xcb::x::Event::ClientMessage(msg)) = event {
                if msg.window() == target && msg.r#type() == xembed_atom {
                    if let xcb::x::ClientMessageData::Data32([_, opcode, _, data1, data2]) =
                        msg.data()
                    {
                        opcodes.push((opcode, data1, data2));
                    }
                }
            }
        }
        Ok(opcodes)
    };
    let sync_and_service = || -> Result<(), String> {
        conn.flush()
            .map_err(|error| format!("flush fake plugin connection: {error}"))?;
        // Round-trip on the fake plugin's connection so the X server has already delivered
        // our request's notifications to the host connection before it polls.
        let _ = conn.wait_for_reply(conn.send_request(&xcb::x::GetInputFocus {}));
        plugin_window
            .service_platform_events()
            .map_err(|error| format!("service XEmbed events: {error}"))?;
        let _ = conn.wait_for_reply(conn.send_request(&xcb::x::GetInputFocus {}));
        Ok(())
    };

    // 1. Asynchronous non-XEmbed child: created directly inside host window with no _XEMBED_INFO.
    let plain_child = create_child(host_window)?;
    sync_and_service()?;
    if map_state(plain_child)? != xcb::x::MapState::Viewable {
        return Err("async non-XEmbed child window was not mapped to Viewable".to_string());
    }
    let plain_msgs = drain_xembed_opcodes(plain_child)?;
    if !plain_msgs
        .iter()
        .any(|&(op, parent, _)| op == XEMBED_EMBEDDED_NOTIFY && parent == host_window.resource_id())
        || !plain_msgs
            .iter()
            .any(|&(op, _, _)| op == XEMBED_WINDOW_ACTIVATE)
        || !plain_msgs.iter().any(|&(op, _, _)| op == XEMBED_FOCUS_IN)
    {
        return Err(format!(
            "async child did not receive full XEmbed handshake: {plain_msgs:?}"
        ));
    }
    conn.send_and_check_request(&xcb::x::DestroyWindow {
        window: plain_child,
    })
    .map_err(|error| format!("destroy plain child: {error}"))?;
    sync_and_service()?;

    // 2. Asynchronous XEmbed child: respects XEMBED_MAPPED=0, maps on 1, unmaps on 0.
    let xembed_child = create_child(host_window)?;
    set_xembed_info(xembed_child, 0, 0)?;
    sync_and_service()?;
    if map_state(xembed_child)? != xcb::x::MapState::Unmapped {
        return Err("XEmbed child with XEMBED_MAPPED=0 was mapped unexpectedly".to_string());
    }
    let xembed_msgs = drain_xembed_opcodes(xembed_child)?;
    if !xembed_msgs.iter().any(|&(op, parent, version)| {
        op == XEMBED_EMBEDDED_NOTIFY && parent == host_window.resource_id() && version == 0
    }) {
        return Err(format!(
            "XEmbed child did not receive version-0 EMBEDDED_NOTIFY: {xembed_msgs:?}"
        ));
    }
    set_xembed_info(xembed_child, 0, XEMBED_MAPPED)?;
    sync_and_service()?;
    if map_state(xembed_child)? != xcb::x::MapState::Viewable {
        return Err("XEmbed child did not map after setting XEMBED_MAPPED=1".to_string());
    }
    set_xembed_info(xembed_child, 0, 0)?;
    sync_and_service()?;
    if map_state(xembed_child)? != xcb::x::MapState::Unmapped {
        return Err("XEmbed child did not unmap after clearing XEMBED_MAPPED".to_string());
    }
    conn.send_and_check_request(&xcb::x::DestroyWindow {
        window: xembed_child,
    })
    .map_err(|error| format!("destroy XEmbed child: {error}"))?;
    sync_and_service()?;

    // 3. Reparented child: created under root, then reparented into host window.
    let reparented_child = create_child(root)?;
    set_xembed_info(reparented_child, 0, XEMBED_MAPPED)?;
    conn.send_and_check_request(&xcb::x::ReparentWindow {
        window: reparented_child,
        parent: host_window,
        x: 0,
        y: 0,
    })
    .map_err(|error| format!("reparent child into host window: {error}"))?;
    sync_and_service()?;
    if map_state(reparented_child)? != xcb::x::MapState::Viewable {
        return Err("reparented XEmbed child was not mapped to Viewable".to_string());
    }
    let reparented_msgs = drain_xembed_opcodes(reparented_child)?;
    if !reparented_msgs
        .iter()
        .any(|&(op, parent, _)| op == XEMBED_EMBEDDED_NOTIFY && parent == host_window.resource_id())
    {
        return Err(format!(
            "reparented child did not receive EMBEDDED_NOTIFY: {reparented_msgs:?}"
        ));
    }
    conn.send_and_check_request(&xcb::x::DestroyWindow {
        window: reparented_child,
    })
    .map_err(|error| format!("destroy reparented child: {error}"))?;
    sync_and_service()?;

    // 4. Transient child: created and destroyed before the host polls events.
    let transient_child = create_child(host_window)?;
    conn.send_and_check_request(&xcb::x::DestroyWindow {
        window: transient_child,
    })
    .map_err(|error| format!("destroy transient child: {error}"))?;
    sync_and_service()?;

    println!(
        "xembed: async create, _XEMBED_INFO map/unmap, reparent, and transient child verified"
    );
    Ok(())
}

/// Drive the same ICCCM request an X11 window manager sends for a title-bar close. This proves
/// the host advertises `WM_DELETE_WINDOW`, observes the event while servicing the editor, and
/// keeps the parent X11 window alive until the caller performs the normal plugin-first teardown.
#[cfg(target_os = "linux")]
fn verify_x11_title_bar_close(
    plugin_window: &mut PluginWindow,
    plugin: &Arc<Mutex<Plugin>>,
    title: &str,
) -> Result<(), String> {
    use xcb::Xid;

    let (connection, screen_number) = xcb::Connection::connect(None)
        .map_err(|error| format!("connect X11 close-test client: {error}"))?;
    let wm_protocols = intern_x11_atom(&connection, b"WM_PROTOCOLS")?;
    let wm_delete_window = intern_x11_atom(&connection, b"WM_DELETE_WINDOW")?;
    let screen = connection
        .get_setup()
        .roots()
        .nth(screen_number as usize)
        .ok_or_else(|| "find X11 screen for close test".to_string())?;
    let window = find_x11_window_by_title(&connection, screen.root(), title)?;

    let protocols = connection
        .wait_for_reply(connection.send_request(&xcb::x::GetProperty {
            delete: false,
            window,
            property: wm_protocols,
            r#type: xcb::x::ATOM_ATOM,
            long_offset: 0,
            long_length: 16,
        }))
        .map_err(|error| format!("read WM_PROTOCOLS: {error}"))?;
    if protocols.r#type() != xcb::x::ATOM_ATOM
        || protocols.format() != 32
        || !protocols
            .value::<u32>()
            .contains(&wm_delete_window.resource_id())
    {
        return Err("editor window does not advertise WM_DELETE_WINDOW".to_string());
    }

    let close = xcb::x::ClientMessageEvent::new(
        window,
        wm_protocols,
        xcb::x::ClientMessageData::Data32([wm_delete_window.resource_id(), 0, 0, 0, 0]),
    );
    connection
        .send_and_check_request(&xcb::x::SendEvent {
            propagate: false,
            destination: xcb::x::SendEventDest::Window(window),
            event_mask: xcb::x::EventMask::empty(),
            event: &close,
        })
        .map_err(|error| format!("send WM_DELETE_WINDOW: {error}"))?;

    // `closed_by_user` remains safe while a caller has the plugin lock: it polls only XCB and
    // records the close request instead of entering the plugin from the window event path.
    let plugin_guard = plugin.lock().unwrap_or_else(|poison| poison.into_inner());
    if !plugin_window.closed_by_user() {
        return Err("editor did not report WM_DELETE_WINDOW".to_string());
    }
    drop(plugin_guard);
    if plugin_window.is_open() {
        return Err("editor stayed open after WM_DELETE_WINDOW".to_string());
    }
    // The host has recorded the request but has not yet detached the plugin or destroyed its X11
    // parent. A query through a separate X11 connection verifies that invariant.
    connection
        .wait_for_reply(connection.send_request(&xcb::x::GetWindowAttributes { window }))
        .map_err(|error| format!("editor parent disappeared before close(): {error}"))?;
    println!("close: X11 WM_DELETE_WINDOW detected before teardown");
    Ok(())
}

#[cfg(target_os = "linux")]
fn intern_x11_atom(connection: &xcb::Connection, name: &[u8]) -> Result<xcb::x::Atom, String> {
    let request = connection.send_request(&xcb::x::InternAtom {
        only_if_exists: false,
        name,
    });
    connection
        .wait_for_reply(request)
        .map(|reply| reply.atom())
        .map_err(|error| format!("intern X11 atom {}: {error}", String::from_utf8_lossy(name)))
}

/// Find the host-created X11 window by its title. Window managers may re-parent clients under
/// decoration windows, so walk the full tree rather than assuming a direct root child.
#[cfg(target_os = "linux")]
fn find_x11_window_by_title(
    connection: &xcb::Connection,
    root: xcb::x::Window,
    title: &str,
) -> Result<xcb::x::Window, String> {
    let mut parents = vec![root];
    let mut matches = Vec::new();
    while let Some(parent) = parents.pop() {
        let tree = connection
            .wait_for_reply(connection.send_request(&xcb::x::QueryTree { window: parent }))
            .map_err(|error| format!("list X11 child windows: {error}"))?;
        for window in tree.children() {
            let property =
                connection.wait_for_reply(connection.send_request(&xcb::x::GetProperty {
                    delete: false,
                    window: *window,
                    property: xcb::x::ATOM_WM_NAME,
                    r#type: xcb::x::ATOM_STRING,
                    long_offset: 0,
                    long_length: title.len() as u32,
                }));
            if property.is_ok_and(|reply| {
                reply.r#type() == xcb::x::ATOM_STRING
                    && reply.format() == 8
                    && reply.value::<u8>() == title.as_bytes()
            }) {
                matches.push(*window);
            }
            parents.push(*window);
        }
    }
    match matches.as_slice() {
        [window] => Ok(*window),
        [] => Err(format!("find X11 editor window titled {title:?}")),
        _ => Err(format!(
            "found {} X11 editor windows titled {title:?}; close-test target is ambiguous",
            matches.len()
        )),
    }
}

/// Verify the editor handshake against a plugin that reports what it saw.
///
/// A plugin without the instrumentation parameters (anything but our own TestSynth) is reported
/// and skipped — there is nothing to read, and the survival checks above already ran.
fn check_instrumentation(plugin: &Plugin) -> Result<(), String> {
    let Some(seen) = read_instrumentation(plugin) else {
        println!("instrumentation: none — plugin does not publish editor probes, skipping");
        return Ok(());
    };
    println!(
        "instrumentation: attached={} last onSize={}x{} content scale={:.2}",
        seen.attached, seen.last_on_size.0, seen.last_on_size.1, seen.scale
    );

    if !seen.attached {
        return Err("the plugin's view never saw IPlugView::attached".to_string());
    }
    if seen.last_on_size != EDITOR_SELF_RESIZE {
        return Err(format!(
            "the view asked the host to resize it to {}x{} and the host answered onSize {}x{} \
             — the resizeView -> container resize -> onSize chain is broken",
            EDITOR_SELF_RESIZE.0, EDITOR_SELF_RESIZE.1, seen.last_on_size.0, seen.last_on_size.1
        ));
    }
    // The window consumes the request while servicing frames. A leftover one means the host
    // recorded the resize but never applied it to the container.
    if let Some(pending) = plugin.take_editor_resize_request() {
        return Err(format!(
            "the host still has an unapplied resize request {pending:?} after servicing frames"
        ));
    }
    // macOS is the one platform where the host always offers a scale factor before attaching
    // (Windows offers it from the window's DPI, X11 has no host-side source for one).
    if cfg!(target_os = "macos") && seen.scale <= 0.0 {
        return Err("the host never offered the view a content scale factor".to_string());
    }
    println!("instrumentation: editor handshake verified end to end");
    Ok(())
}

/// Read the editor probes, or `None` when this plugin does not publish them.
fn read_instrumentation(plugin: &Plugin) -> Option<EditorInstrumentation> {
    let parameters = plugin.get_parameters().ok()?;
    // Match on id *and* title *and* the read-only flag. Plenty of plugins own id 1000 already —
    // Dexed's MIDI CC map does — and mistaking one of those for a probe would fail the run for
    // no reason at all.
    let published = EDITOR_PROBES.iter().all(|(id, title)| {
        parameters
            .iter()
            .any(|p| p.id == *id && p.name == *title && p.is_read_only)
    });
    if !published {
        return None;
    }
    let read = |id| plugin.get_parameter(id).unwrap_or(0.0);
    Some(EditorInstrumentation {
        attached: read(EDITOR_ATTACHED_PARAM_ID) >= 0.5,
        last_on_size: (
            (read(EDITOR_WIDTH_PARAM_ID) * EDITOR_SIZE_SCALE).round() as i32,
            (read(EDITOR_HEIGHT_PARAM_ID) * EDITOR_SIZE_SCALE).round() as i32,
        ),
        scale: (read(EDITOR_SCALE_PARAM_ID) * EDITOR_SCALE_SCALE) as f32,
    })
}

fn default_plugin_path() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../test_plugins/Dexed.vst3").to_string()
}
