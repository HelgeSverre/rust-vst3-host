//! Diagnostic for issue #26: does the plugin editor's child X11 window end up *mapped*?
//!
//! Black-box: opens the editor through `PluginWindow` exactly as a host would, then watches the
//! X server from a second connection — finds the host window by its `WM_NAME`, walks its tree and
//! reports every descendant's `map_state`. A blank editor is a child in `Unmapped`.
//!
//! ```bash
//! cargo run -p vst3-host --example x11_child_probe -- /usr/lib/vst3/sforzando.vst3 [instances]
//! ```
//! Exits 0 when every instance has at least one viewable child, 1 otherwise.

#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use vst3_host::prelude::*;

/// One child window: its id, a human-readable state string, and its size.
#[cfg(target_os = "linux")]
type Child = (u32, String, (u16, u16));
/// One host window: its title (with id) and its children.
#[cfg(target_os = "linux")]
type HostWindow = (String, Vec<Child>);

#[cfg(target_os = "linux")]
fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .unwrap_or_else(|| "/usr/lib/vst3/sforzando.vst3".to_string());
    let instances: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(2);
    let seconds: u64 = std::env::var("PROBE_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);

    let mut host = Vst3Host::builder()
        .sample_rate(48_000.0)
        .block_size(512)
        .build()
        .expect("build host");

    let mut windows = Vec::new();
    let mut links = Vec::new();
    let mut titles = Vec::new();
    for i in 0..instances {
        let plugin = host.load_plugin(&path).expect("load plugin");
        println!(
            "[{i}] loaded: {} (has_editor={})",
            plugin.info().name,
            plugin.has_editor()
        );
        let title = format!("{} - VST3", plugin.info().name);
        let link = plugin
            .control_link()
            .map(|l| (l, plugin.info().name.clone()))
            .expect("control link");
        links.push(link.0.clone());
        titles.push(title);
        let plugin = Arc::new(Mutex::new(plugin));
        let mut window = PluginWindow::with_link(plugin.clone(), Some(link));
        window.open().expect("open editor");
        println!("[{i}] editor window opened");
        windows.push(window);
    }

    // Second X connection: a pure observer, like `xwininfo -tree`.
    let (conn, screen_num) = xcb::Connection::connect(None).expect("observer X connection");
    let root = conn
        .get_setup()
        .roots()
        .nth(screen_num as usize)
        .expect("screen")
        .root();

    let start = Instant::now();
    let mut last_report = Instant::now() - Duration::from_secs(10);
    let mut final_report: Vec<HostWindow> = Vec::new();

    while start.elapsed() < Duration::from_secs(seconds) {
        for w in &windows {
            let _ = w.service_platform_events();
        }
        for l in &links {
            l.service_run_loop();
        }
        std::thread::sleep(Duration::from_millis(16));

        if last_report.elapsed() >= Duration::from_secs(1) {
            last_report = Instant::now();
            let report = survey(&conn, root, &titles);
            println!("--- t={:>4}ms ---", start.elapsed().as_millis());
            for (title, children) in &report {
                if children.is_empty() {
                    println!("  {title}: NO CHILD WINDOWS");
                }
                for (id, state, (w, h)) in children {
                    println!("  {title}: child 0x{id:x} {state} {w}x{h}");
                }
            }
            final_report = report;
        }
    }

    for w in &mut windows {
        w.close();
    }

    let mut failures = 0;
    println!("\n=== verdict ===");
    for (title, children) in &final_report {
        let viewable = children
            .iter()
            .filter(|(_, s, _)| s.starts_with("Viewable"))
            .count();
        if viewable == 0 {
            println!(
                "FAIL  {title}: {} child window(s), none viewable",
                children.len()
            );
            failures += 1;
        } else {
            println!("PASS  {title}: {viewable} viewable child window(s)");
        }
    }
    if final_report.len() != windows.len() {
        println!(
            "FAIL  found {} host window(s) on the X server, expected {}",
            final_report.len(),
            windows.len()
        );
        failures += 1;
    }
    std::process::exit(if failures == 0 { 0 } else { 1 });
}

/// Every host window matching one of `titles`, with each of its children's map state.
#[cfg(target_os = "linux")]
fn survey(conn: &xcb::Connection, root: xcb::x::Window, titles: &[String]) -> Vec<HostWindow> {
    use xcb::Xid;
    let mut out: Vec<HostWindow> = Vec::new();
    let tree = match conn.wait_for_reply(conn.send_request(&xcb::x::QueryTree { window: root })) {
        Ok(t) => t,
        Err(_) => return out,
    };
    for &top in tree.children() {
        let Some(name) = wm_name(conn, top) else {
            continue;
        };
        if !titles.contains(&name) {
            continue;
        }
        let mut children = Vec::new();
        if let Ok(sub) = conn.wait_for_reply(conn.send_request(&xcb::x::QueryTree { window: top }))
        {
            for &child in sub.children() {
                let state = match conn.wait_for_reply(
                    conn.send_request(&xcb::x::GetWindowAttributes { window: child }),
                ) {
                    Ok(attrs) => match attrs.map_state() {
                        xcb::x::MapState::Unmapped => "Unmapped",
                        xcb::x::MapState::Unviewable => "Unviewable",
                        xcb::x::MapState::Viewable => "Viewable",
                    },
                    Err(_) => "QueryFailed",
                };
                let geom = conn
                    .wait_for_reply(conn.send_request(&xcb::x::GetGeometry {
                        drawable: xcb::x::Drawable::Window(child),
                    }))
                    .map(|g| (g.width(), g.height()))
                    .unwrap_or((0, 0));
                let xembed = xembed_info(conn, child)
                    .map(|(v, f)| {
                        format!(
                            "_XEMBED_INFO{{version={v},flags={f:#x},MAPPED={}}}",
                            f & 1 == 1
                        )
                    })
                    .unwrap_or_else(|| "_XEMBED_INFO=absent".to_string());
                children.push((child.resource_id(), format!("{state} {xembed}"), geom));
            }
        }
        out.push((format!("{name} [0x{:x}]", top.resource_id()), children));
    }
    out
}

/// The child's `_XEMBED_INFO` as `(version, flags)`. Absent means the plugin never set it.
#[cfg(target_os = "linux")]
fn xembed_info(conn: &xcb::Connection, window: xcb::x::Window) -> Option<(u32, u32)> {
    let atom = conn
        .wait_for_reply(conn.send_request(&xcb::x::InternAtom {
            only_if_exists: true,
            name: b"_XEMBED_INFO",
        }))
        .ok()?
        .atom();
    if atom == xcb::x::ATOM_NONE {
        return None;
    }
    let reply = conn
        .wait_for_reply(conn.send_request(&xcb::x::GetProperty {
            delete: false,
            window,
            property: atom,
            r#type: xcb::x::ATOM_ANY,
            long_offset: 0,
            long_length: 2,
        }))
        .ok()?;
    if reply.r#type() == xcb::x::ATOM_NONE || reply.format() != 32 {
        return None;
    }
    let vals = reply.value::<u32>();
    if vals.len() < 2 {
        return None;
    }
    Some((vals[0], vals[1]))
}

#[cfg(target_os = "linux")]
fn wm_name(conn: &xcb::Connection, window: xcb::x::Window) -> Option<String> {
    let reply = conn
        .wait_for_reply(conn.send_request(&xcb::x::GetProperty {
            delete: false,
            window,
            property: xcb::x::ATOM_WM_NAME,
            r#type: xcb::x::ATOM_STRING,
            long_offset: 0,
            long_length: 256,
        }))
        .ok()?;
    if reply.r#type() != xcb::x::ATOM_STRING || reply.format() != 8 {
        return None;
    }
    let bytes = reply.value::<u8>();
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(bytes).to_string())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("x11_child_probe is Linux-only");
    std::process::exit(2);
}
