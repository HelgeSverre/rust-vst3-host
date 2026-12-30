use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use vst3_host::midi::MidiChannel;
use vst3_host::{AudioHandle, PeakMeter, Vst3Host};

// Import modules
mod automation;
mod data_structures;
mod midi_input;
mod midi_player;

use automation::{AutomationState, Shape};
use midi_input::MidiInputState;
use midi_player::MidiFilePlayer;

/// Scan for installed VST3 plugin paths via the `vst3-host` library (lightweight —
/// lists `.vst3` bundles without loading them).
fn discover_vst3_paths(custom_paths: &[String]) -> Vec<String> {
    let mut builder = vst3_host::Vst3Host::builder().scan_default_paths();
    for p in custom_paths {
        builder = builder.add_scan_path(p);
    }
    let host = match builder.build() {
        Ok(h) => h,
        Err(_) => return Vec::new(),
    };
    let mut paths: Vec<String> = host
        .scan_plugin_paths()
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

use data_structures::MidiDirection;

// MIDI note conversion helpers — delegate to the vst3-host library (C3 = MIDI 60).
fn midi_note_to_name(note: u8) -> String {
    vst3_host::midi::note_to_name(note)
}

fn note_name_to_midi(name: &str) -> Option<u8> {
    vst3_host::midi::name_to_note(name)
}

// Default plugin to auto-load at startup — the bundled Dexed test plugin (a full-featured
// FM synth, a good exercise of params/MIDI/audio). Relative to the repo root, which is the
// working directory under `just inspector` / `cargo run`. If it isn't present, startup falls
// back to the last-loaded plugin from the previous session, then to loading nothing. The user
// can load any discovered plugin from the Plugins tab. The library resolves the VST3 bundle's
// binary internally, so the inspector only deals with the `.vst3` bundle path.
const PLUGIN_PATH: &str = "test_plugins/Dexed.vst3";

#[derive(Debug, Clone)]
struct PluginInfo {
    // Accurate plugin-level metadata from the library (name, vendor, version, category,
    // MIDI/audio capability, uid) — surfaced as the identity summary.
    summary: vst3_host::PluginInfo,
    factory_info: FactoryInfo,
    classes: Vec<ClassInfo>,
    component_info: Option<ComponentInfo>,
    controller_info: Option<ControllerInfo>,
    has_gui: bool,
    gui_size: Option<(i32, i32)>,
}

#[derive(Debug, Clone)]
struct FactoryInfo {
    vendor: String,
    url: String,
    email: String,
    flags: i32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // UI model: not every field is shown yet
struct ClassInfo {
    name: String,
    category: String,
    class_id: String,
    cardinality: i32,
    version: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct ComponentInfo {
    bus_count_inputs: i32,
    bus_count_outputs: i32,
    audio_inputs: Vec<BusInfo>,
    audio_outputs: Vec<BusInfo>,
    event_inputs: Vec<BusInfo>,
    event_outputs: Vec<BusInfo>,
    supports_processing: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct BusInfo {
    name: String,
    bus_type: i32,
    flags: i32,
    channel_count: i32,
}

#[derive(Debug, Clone)]
struct ControllerInfo {
    parameter_count: i32,
    parameters: Vec<ParameterInfo>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct ParameterInfo {
    id: u32,
    title: String,
    short_title: String,
    units: String,
    step_count: i32,
    default_normalized_value: f64,
    unit_id: i32,
    flags: i32,
    current_value: f64,
}

/// Headless self-test: drive the `vst3-host` library end to end (discover → introspect
/// → load → parameters → offline render) and report. Lets the inspector's library integration
/// be verified without launching the GUI or opening an audio device. Returns a process exit code.
fn run_selftest(path: &str) -> i32 {
    use vst3_host::{midi::MidiChannel, Vst3Host};

    println!("=== vst3-inspector self-test: {path} ===");

    // 1. Discovery via the library (Slice 1).
    match Vst3Host::builder().scan_default_paths().build() {
        Ok(h) => println!(
            "discovery: {} plugin paths found",
            h.scan_plugin_paths().len()
        ),
        Err(e) => {
            eprintln!("FAIL: build host: {e}");
            return 1;
        }
    }

    // 2. Deep introspection (Slice 0).
    let detail = match vst3_host::get_detailed_plugin_info(std::path::Path::new(path)) {
        Ok(d) => {
            println!(
                "introspect: {} by {} — {} classes, {} audio-out bus(es)",
                d.info.name,
                d.factory.vendor,
                d.classes.len(),
                d.buses.audio_outputs.len()
            );
            d
        }
        Err(e) => {
            eprintln!("FAIL: introspect {path}: {e}");
            return 1;
        }
    };

    // Only a plugin that accepts MIDI can answer the held note below with sound.
    let expects_audio = detail.info.has_midi_input;

    // 3. Load + parameters + offline render.
    let mut host = match Vst3Host::builder()
        .sample_rate(48000.0)
        .block_size(512)
        .build()
    {
        Ok(h) => h,
        Err(e) => {
            eprintln!("FAIL: build host: {e}");
            return 1;
        }
    };
    let mut plugin = match host.load_plugin(path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("FAIL: load {path}: {e}");
            return 1;
        }
    };
    let param_count = plugin.get_parameters().map(|p| p.len()).unwrap_or(0);
    println!("load: {} — {param_count} parameters", plugin.info().name);

    // 3b. JSON export — the "Copy JSON" capability (full report → valid JSON). Reuses the
    // introspection from step 2 plus the loaded plugin's parameters.
    match plugin.get_parameters() {
        Ok(params) => {
            let report = vst3_host::PluginReport::new(detail, params);
            match report.to_json() {
                Ok(json) => {
                    if serde_json::from_str::<serde_json::Value>(&json).is_err() {
                        eprintln!("FAIL: PluginReport produced invalid JSON");
                        return 1;
                    }
                    println!(
                        "export: PluginReport JSON {} bytes, {} params, version={:?} category={:?} midi_in={} midi_out={}",
                        json.len(),
                        report.parameters.len(),
                        report.detailed.info.version,
                        report.detailed.info.category,
                        report.detailed.info.has_midi_input,
                        report.detailed.info.has_midi_output,
                    );
                }
                Err(e) => {
                    eprintln!("FAIL: to_json: {e}");
                    return 1;
                }
            }
        }
        Err(e) => {
            eprintln!("FAIL: get parameters for report: {e}");
            return 1;
        }
    }

    // Render into memory: opening a device can change its sample rate, and stopping a
    // stream while a note is sounding can click. Neither belongs in a headless self-test.
    const SILENCE_THRESHOLD: f32 = 1e-4;
    let rendered = (|| -> vst3_host::Result<f32> {
        let mut buffers = plugin.create_bus_audio_buffers(512)?;
        plugin.start_processing()?;
        plugin.send_midi_note(60, 110, MidiChannel::Ch1)?;
        let mut peak = 0.0f32;
        // Half a second of samples, independent of wall-clock scheduling or hardware.
        for _ in 0..47 {
            plugin.process_bus_audio(&mut buffers)?;
            for sample in buffers
                .outputs
                .iter()
                .flat_map(|bus| bus.channels.iter().flatten())
            {
                if !sample.is_finite() {
                    return Err(vst3_host::Error::Other("non-finite audio sample".into()));
                }
                peak = peak.max(sample.abs());
            }
        }
        plugin.send_midi_note_off(60, MidiChannel::Ch1)?;
        plugin.process_bus_audio(&mut buffers)?;
        plugin.stop_processing()?;
        Ok(peak)
    })();
    let peak = match rendered {
        Ok(peak) => peak,
        Err(e) => {
            eprintln!("FAIL: offline render: {e}");
            return 1;
        }
    };
    println!("offline render: max output peak {peak:.4}");
    if peak <= SILENCE_THRESHOLD {
        if expects_audio {
            eprintln!(
                "FAIL: no audio from a held C3 (peak {peak:.6} <= {SILENCE_THRESHOLD}) — \
                 the plugin rendered silence"
            );
            return 1;
        }
        println!("offline render: plugin takes no MIDI input, so silence is expected here");
    }
    println!("SELFTEST OK");
    0
}

/// Apply a Catppuccin Frappé-flavoured dark theme to egui. Hand-rolled rather than using the
/// `catppuccin-egui` crate, which lags egui's releases.
fn apply_frappe_theme(ctx: &egui::Context) {
    use egui::Color32;
    let base = Color32::from_rgb(0x30, 0x34, 0x46);
    let mantle = Color32::from_rgb(0x29, 0x2c, 0x3c);
    let surface0 = Color32::from_rgb(0x41, 0x45, 0x59);
    let surface1 = Color32::from_rgb(0x51, 0x57, 0x6d);
    let text = Color32::from_rgb(0xc6, 0xd0, 0xf5);
    let blue = Color32::from_rgb(0x8c, 0xaa, 0xee);

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(text);
    v.panel_fill = base;
    v.window_fill = mantle;
    v.extreme_bg_color = mantle;
    v.faint_bg_color = surface0;
    v.hyperlink_color = blue;
    v.widgets.noninteractive.bg_fill = base;
    v.widgets.inactive.bg_fill = surface0;
    v.widgets.hovered.bg_fill = surface1;
    v.widgets.active.bg_fill = surface1;
    v.selection.bg_fill = blue.gamma_multiply(0.4);
    v.selection.stroke = egui::Stroke::new(1.0_f32, blue);
    ctx.set_visuals(v);
}

fn main() {
    // Headless self-test mode: `vst3-inspector --selftest [plugin.vst3]`.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        let path = args
            .iter()
            .skip_while(|a| a.as_str() != "--selftest")
            .nth(1)
            .cloned()
            .unwrap_or_else(|| "test_plugins/Dexed.vst3".to_string());
        let code = run_selftest(&path);
        vst3_host::unload_idle_modules();
        std::process::exit(code);
    }

    println!("Starting VST3 Host...");

    // Restore the last window size (falling back to the default) from saved preferences.
    let startup_prefs = Preferences::load();
    let (win_w, win_h) = startup_prefs.window_size.unwrap_or((1200.0, 800.0));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([win_w, win_h])
            .with_title("VST3 Plugin Inspector"),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "VST3 Plugin Inspector",
        options,
        Box::new(|cc| {
            apply_frappe_theme(&cc.egui_ctx);

            let mut inspector = VST3Inspector::from_path(PLUGIN_PATH);

            // Scan for available plugins
            inspector.discovered_plugins =
                discover_vst3_paths(&inspector.preferences.custom_plugin_paths);

            // Load the default plugin, or fall back to the last-loaded plugin from the
            // previous session if the default isn't present.
            let default_path = inspector.plugin_path.clone();
            let to_load = if std::path::Path::new(&default_path).exists() {
                Some(default_path)
            } else {
                inspector
                    .preferences
                    .last_loaded_plugin
                    .clone()
                    .filter(|p| std::path::Path::new(p).exists())
            };
            match to_load {
                Some(path) => {
                    inspector.plugin_path = path.clone();
                    inspector.load_plugin(path);
                }
                None => println!("No default or last-loaded plugin found, none loaded at startup"),
            }

            Ok(Box::new(inspector))
        }),
    );

    // The app and its plugins are gone; give each resident module its exit call.
    vst3_host::unload_idle_modules();
}

#[derive(Debug, Clone)]
struct MidiEvent {
    timestamp: Instant,
    direction: MidiDirection,
    event_type: MidiEventType,
    channel: u8,
    data1: u8,
    data2: u8,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // full MIDI taxonomy; not every variant is produced yet
enum MidiEventType {
    NoteOn {
        pitch: i16,
        velocity: f32,
        channel: i16,
    },
    NoteOff {
        pitch: i16,
        velocity: f32,
        channel: i16,
    },
    ControlChange {
        controller: u8,
        value: u8,
        channel: i16,
    },
    ProgramChange {
        program: u8,
        channel: i16,
    },
    PitchBend {
        value: i16,
        channel: i16,
    },
    Aftertouch,
    ChannelPressure,
    SystemExclusive,
    Clock,
    Start,
    Continue,
    Stop,
    ActiveSensing,
    Reset,
    Other {
        status: u8,
        data1: u8,
        data2: u8,
    },
}

#[derive(Debug, Clone)]
struct MidiEventFilter {
    show_note_events: bool,
    show_cc_events: bool,
    show_program_change: bool,
    show_pitch_bend: bool,
    show_aftertouch: bool,
    show_system_events: bool,
    show_clock_events: bool,
    show_active_sensing: bool,
}

impl Default for MidiEventFilter {
    fn default() -> Self {
        Self {
            show_note_events: true,
            show_cc_events: true,
            show_program_change: true,
            show_pitch_bend: true,
            show_aftertouch: true,
            show_system_events: true,
            show_clock_events: true,
            show_active_sensing: false, // Off by default as it's spammy
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)] // tolerate older config files missing the newer session fields
struct Preferences {
    custom_plugin_paths: Vec<String>,
    last_loaded_plugin: Option<String>,
    auto_start_processing: bool,
    window_size: Option<(f32, f32)>,
    // Session state restored on next launch.
    last_tab: Option<Tab>,
    last_midi_channel: Option<i16>,
}

impl Preferences {
    fn load() -> Self {
        if let Some(config_dir) = directories::ProjectDirs::from("com", "vst-host", "vst-host") {
            let config_path = config_dir.config_dir().join("preferences.json");
            if let Ok(data) = std::fs::read_to_string(config_path) {
                if let Ok(prefs) = serde_json::from_str(&data) {
                    return prefs;
                }
            }
        }
        Self::default()
    }

    fn save(&self) -> Result<(), std::io::Error> {
        if let Some(config_dir) = directories::ProjectDirs::from("com", "vst-host", "vst-host") {
            let config_dir = config_dir.config_dir();
            std::fs::create_dir_all(config_dir)?;
            let config_path = config_dir.join("preferences.json");
            let data = serde_json::to_string_pretty(self)?;
            std::fs::write(config_path, data)?;
        }
        Ok(())
    }
}

/// Result of a background plugin load, sent back to the UI thread.
/// Introspection running on a background thread (so a slow plugin can't freeze the UI). Only the
/// *inspection* happens off-thread: the instance it creates is transient. Actually loading the
/// plugin we keep — and whose editor we later open — has to happen on the UI thread, because a
/// plugin that builds its controller's resources on the calling thread will crash when its editor
/// is opened from a different one (see `docs/explanation/threading.md`).
struct PendingLoad {
    name: String,
    /// Kept so the UI thread can do the actual load once introspection lands.
    path: String,
    /// Restore this state blob onto the freshly loaded plugin (used by the WAV export, which
    /// reloads the live instance and must put the user's tweaks back).
    restore_state: Option<Vec<u8>>,
    rx: std::sync::mpsc::Receiver<Result<vst3_host::DetailedPluginInfo, String>>,
}

/// The action waiting on an in-flight file dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    AddPluginFolder,
    LoadMidiFile,
    SavePreset,
    LoadPreset,
    ExportWav,
}

/// A native file dialog running alongside the UI.
///
/// A blocking `rfd::FileDialog` takes over the platform's event loop, which stops `update()` —
/// and with it the plugin editor's run-loop servicing and the MIDI file player's clock. The
/// async dialog is started when the button is clicked and polled from `update()` instead, so the
/// app keeps running while it is on screen.
struct PendingFileDialog {
    kind: DialogKind,
    future: Pin<Box<dyn Future<Output = Option<rfd::FileHandle>>>>,
}

struct VST3Inspector {
    /// The plugin the app was last asked to load: the startup default, then whatever the user
    /// picked. Says nothing about whether that load worked — `loaded_plugin_path` does.
    plugin_path: String,
    /// The plugin that is actually loaded and playing — set only once a load succeeds, so a
    /// failed load leaves the previous plugin (or nothing) marked as current and stays retryable.
    loaded_plugin_path: Option<String>,
    plugin_info: Option<PluginInfo>,
    // Prebuilt JSON export of the current plugin (PluginReport), for the "Copy JSON" button.
    // Built at load time so the button never re-introspects a loaded plugin.
    report_json: Option<String>,
    // The plugin's native editor window while open (standalone; dropped to close).
    plugin_window: Option<vst3_host::PluginWindow>,
    // Plugin discovery
    discovered_plugins: Vec<String>,
    // The `vst3-host` library host (built once, used to load plugins).
    host: Vst3Host,
    // The currently loaded + playing plugin. `Some` when a plugin is loaded; the
    // `Plugin` lives entirely inside this `AudioHandle` for its whole lifetime.
    audio: Option<AudioHandle>,
    // An in-flight load running on a background thread, so a slow or hanging plugin can't
    // freeze the UI. Polled each frame in `update`; resolves to the loaded plugin or an error.
    pending_load: Option<PendingLoad>,
    // Last user-facing error/status message, shown in the header and auto-cleared.
    last_error: Option<String>,
    // When `last_error` was set, for the auto-clear timer.
    last_error_time: Option<Instant>,
    // GUI management
    gui_attached: bool,
    // Parameter editing
    selected_parameter: Option<usize>,
    // Parameter table UI
    parameter_search: String,
    parameter_filter: ParameterFilter,
    show_only_modified: bool,
    table_scroll_to_selected: bool,
    // Pagination
    current_page: usize,
    items_per_page: usize,
    // Tab management
    current_tab: Tab,
    // Inline editing state
    parameter_being_edited: Option<u32>,
    // Whether the loaded plugin is currently processing (cached from the library).
    is_processing: bool,
    // Host configuration
    block_size: i32,
    sample_rate: f64,
    // Virtual keyboard state
    pressed_keys: HashSet<i16>,
    selected_midi_channel: i16, // 0-15 for MIDI channels 1-16
    // MIDI monitoring
    midi_events: Arc<Mutex<Vec<MidiEvent>>>,
    midi_event_filter: MidiEventFilter,
    midi_monitor_paused: Arc<Mutex<bool>>,
    max_midi_events: usize,
    // Preferences
    preferences: Preferences,
    // VU meters: the library's PeakMeter handles falling ballistics + timed peak-hold.
    meter_left: Arc<Mutex<PeakMeter>>,
    meter_right: Arc<Mutex<PeakMeter>>,
    // A/B preset compare: two captured state snapshots + which is currently applied.
    slot_a: Option<Vec<u8>>,
    slot_b: Option<Vec<u8>>,
    active_slot: Option<AbSlot>,
    // Parameter-automation demo state.
    automation: AutomationState,
    // MIDI file (.mid) player.
    midi_player: MidiFilePlayer,
    // Live hardware MIDI input forwarding.
    midi_input: MidiInputState,
    // Cached list of available MIDI input port names (refreshed on demand).
    midi_input_ports: Vec<String>,
    // A file dialog on screen right now, polled each frame instead of blocking the UI thread.
    pending_dialog: Option<PendingFileDialog>,
}

/// One of the two A/B compare slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbSlot {
    A,
    B,
}

/// Display label for an A/B slot.
fn ab_slot_label(slot: AbSlot) -> &'static str {
    match slot {
        AbSlot::A => "A",
        AbSlot::B => "B",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Tab {
    Plugins,
    Plugin,
    Processing,
    MidiMonitor,
}

#[derive(Debug, Clone, PartialEq)]
enum ParameterFilter {
    All,
    Writable,
    ReadOnly,
    HasSteps,
    HasUnits,
}

impl eframe::App for VST3Inspector {
    // Required by `eframe::App` but unused: this app builds its panels on the `Context` in
    // `update` (called each frame) rather than on this `Ui`.
    fn ui(&mut self, _ui: &mut egui::Ui, _frame: &mut eframe::Frame) {}

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Finalize any background plugin load that has completed.
        self.poll_pending_load();

        // Resolve a file dialog the user has answered.
        self.poll_file_dialog();

        // Give the editor window its per-frame service slot: plugin-initiated resizes (a VSTGUI
        // zoom asks the host to grow the window) and, on Windows, queued DPI changes.
        self.service_plugin_window();

        // The plugin's editor window has its own close button, which tells neither the plugin nor
        // us. Poll it so the header button and `gui_attached` follow the window that is actually
        // on screen, and so the editor is detached properly rather than left on a dead window.
        if self.plugin_window.as_ref().is_some_and(|w| !w.is_open()) {
            self.close_plugin_gui();
        }

        // Auto-clear the status/error line a few seconds after it was set.
        if self
            .last_error_time
            .is_some_and(|t| t.elapsed() > Duration::from_secs(3))
        {
            self.last_error = None;
            self.last_error_time = None;
        }

        // Pull current output levels, plugin-emitted MIDI, and plugin-side parameter edits.
        self.update_vu_meters();
        self.poll_plugin_output_midi();
        self.poll_plugin_parameter_changes();
        self.service_plugin_run_loop();

        // Drive the parameter-automation demo at UI cadence while it's enabled.
        if let Some(value) = self.automation.value_now(Instant::now()) {
            if let Some(id) = self.automation.param_id {
                let _ = self.set_parameter_value(id, value);
                self.automation.last_value = value;
            }
        }

        // Replay any MIDI file events that have come due, onto the live plugin, logging them in
        // the monitor like the virtual-keyboard and hardware paths do.
        if self.midi_player.is_playing() {
            let due = self.midi_player.tick(Instant::now());
            let mut dropped = 0usize;
            if let Some(audio) = &self.audio {
                for &ev in &due {
                    self.log_incoming_midi(ev);
                    // The control ring is bounded; a rejected event never reaches the plugin, and
                    // a lost note-off rings forever, so it must not pass silently.
                    if !audio.send_midi(ev) {
                        dropped += 1;
                    }
                }
            }
            if dropped > 0 {
                self.set_error(format!(
                    "MIDI file: {dropped} event(s) dropped — the plugin's control queue is full"
                ));
            }
        }

        // Forward any live hardware-MIDI events (parsed on the device callback thread) to the
        // plugin from here on the UI thread, and log them to the monitor as Input.
        let device_events = self.midi_input.drain();
        if !device_events.is_empty() {
            if let Some(audio) = &self.audio {
                for &ev in &device_events {
                    audio.send_midi(ev);
                }
            }
            for ev in device_events {
                self.log_incoming_midi(ev);
            }
        }

        // Drive a continuous render loop. egui is reactive by default (it repaints only when an
        // event wakes the loop), which makes a host UI feel dead between events and — worse —
        // lets a click that doesn't move the mouse sit unprocessed until the next event arrives
        // (the bare pointer-up doesn't reliably schedule a fresh frame). An unbounded
        // `request_repaint()` runs the loop at the monitor refresh rate so input is always
        // processed promptly and the meters/MIDI monitor stay live. The per-frame work is cheap
        // because all control + feedback go through lock-free side channels rather than the audio
        // mutex, so it never contends with the audio thread.
        ctx.request_repaint();

        // Build the single root `Ui` that every panel is shown inside. Panels reserve space from
        // their parent `Ui` (a top panel advances the cursor, the central panel fills the
        // remainder), so showing them in sequence on this one `root_ui` yields the
        // header→side→central layout. `root_ui` must stay the *only* top-level `Ui` in `update()`
        // for that to hold; it does not auto-fit the window to content, which is fine since the
        // window is user-resizable.
        let mut root_ui = egui::Ui::new(
            ctx.clone(),
            egui::Id::new("inspector_root"),
            egui::UiBuilder::new()
                .layer_id(egui::LayerId::background())
                .max_rect(ctx.content_rect()),
        );
        root_ui.set_clip_rect(ctx.content_rect());

        // Top header panel
        egui::Panel::top("header").show_inside(&mut root_ui, |ui| {
            ui.add_space(8.0);

            // Plugin info - always shown at top
            ui.horizontal(|ui| {
                // Plugin info - left side
                ui.vertical(|ui| {
                    ui.heading(
                        self.plugin_info
                            .as_ref()
                            .and_then(|p| p.classes.first())
                            .map_or("VST3 Plugin Inspector", |c| &c.name)
                            .to_string(),
                    );
                    ui.label(format!(
                        "by {}",
                        self.plugin_info
                            .as_ref()
                            .map_or("Unknown", |p| &p.factory_info.vendor)
                    ));

                    // Show an in-flight load, then any error.
                    if let Some(pending) = &self.pending_load {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.colored_label(
                                egui::Color32::LIGHT_BLUE,
                                format!("Loading {}…", pending.name),
                            );
                        });
                    }
                    if let Some(err) = &self.last_error {
                        ui.colored_label(egui::Color32::ORANGE, err.clone());
                    }
                });

                // Push GUI button to the right - only show on Plugin tab
                if self.current_tab != Tab::Plugins {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Large GUI button
                        if self.plugin_info.as_ref().is_some_and(|p| p.has_gui) {
                            if self.gui_attached {
                                if ui
                                    .add_sized([120.0, 40.0], egui::Button::new("Close GUI"))
                                    .clicked()
                                {
                                    self.close_plugin_gui();
                                }
                            } else if ui
                                .add_sized([120.0, 40.0], egui::Button::new("Open GUI"))
                                .clicked()
                            {
                                if let Err(e) = self.create_plugin_gui() {
                                    self.set_error(format!("Failed to create plugin GUI: {e}"));
                                }
                            }
                        } else {
                            // Show disabled button when no GUI is available
                            ui.add_enabled_ui(false, |ui| {
                                ui.add_sized([120.0, 40.0], egui::Button::new("No GUI"));
                            });
                        }
                    });
                }
            });

            ui.separator();
            ui.add_space(4.0);

            // Tab buttons
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.current_tab, Tab::Plugins, "Plugins");
                ui.selectable_value(&mut self.current_tab, Tab::Plugin, "Plugin");
                ui.selectable_value(&mut self.current_tab, Tab::Processing, "Processing");
                ui.selectable_value(&mut self.current_tab, Tab::MidiMonitor, "MIDI Monitor");
            });
            ui.add_space(8.0);
        });

        // Route to appropriate tab content
        match self.current_tab {
            Tab::Plugins => self.show_plugins_tab(&mut root_ui),
            Tab::Plugin => self.show_plugin_tab(&mut root_ui),
            Tab::Processing => self.show_processing_tab(&mut root_ui),
            Tab::MidiMonitor => self.show_midi_monitor_tab(&mut root_ui),
        }

        // Persist session state (tab, channel, window size) whenever it changes, so the next
        // launch restores it. Captured here after the UI ran, debounced to only write on change.
        self.persist_session_if_changed(ctx);
    }
}

impl VST3Inspector {
    /// Drain MIDI the plugin emitted during processing (arpeggiators, MPE, step
    /// sequencers, ...) and log it in the MIDI monitor as Output. The plugin only emits
    /// while it is processing audio, so this is a no-op when nothing is playing.
    fn poll_plugin_output_midi(&mut self) {
        use vst3_host::midi::MidiEvent;
        // Lock-free: the audio callback drains the plugin's output MIDI into a ring; we pop it
        // here without ever touching the audio mutex.
        let events = match &self.audio {
            Some(a) => a.drain_output_midi(),
            None => return,
        };
        for ev in events {
            let (ty, ch, d1, d2): (u16, u8, u8, u8) = match ev {
                MidiEvent::NoteOn {
                    channel,
                    note,
                    velocity,
                } => (0, channel.as_index(), note, velocity),
                MidiEvent::NoteOff {
                    channel,
                    note,
                    velocity,
                } => (1, channel.as_index(), note, velocity),
                MidiEvent::ControlChange {
                    channel,
                    controller,
                    value,
                } => (3, channel.as_index(), controller, value),
                MidiEvent::ProgramChange { channel, program } => {
                    (4, channel.as_index(), program, 0)
                }
                // 5, not 2: channel pressure carries no key number, so logging it as
                // poly-aftertouch would render the pressure as a note.
                MidiEvent::ChannelAftertouch { channel, pressure } => {
                    (5, channel.as_index(), pressure, 0)
                }
                MidiEvent::PolyAftertouch {
                    channel,
                    note,
                    pressure,
                } => (2, channel.as_index(), note, pressure),
                // PitchBend and any future variants aren't shown in the monitor's note grid.
                _ => continue,
            };
            self.log_midi_event(MidiDirection::Output, ty, ch, d1, d2);
        }
    }

    /// Reflect parameter changes the plugin made through its own editor (turning a knob in
    /// the plugin GUI calls back via the component handler) into the inspector's parameter
    /// list, so the displayed values stay in sync with the plugin's editor.
    /// Drive the plugin editor's run-loop services while its window is open. On Linux, VSTGUI
    /// editors register their X11 file descriptors and timers with the host frame and only paint
    /// or respond when the host services them — `update()` runs at the monitor refresh rate (see
    /// the unconditional `request_repaint()` below), which is the cadence the library asks for.
    /// A no-op on other platforms, so the call stays platform-agnostic here.
    /// Let the editor window apply the window-level work that has to reach the plugin: a resize
    /// the plugin asked for through `IPlugFrame`, and (on Windows) a queued DPI change. The
    /// library call is non-blocking — it skips a frame rather than stall behind the audio
    /// callback — so this is safe to run unconditionally at UI cadence.
    fn service_plugin_window(&mut self) {
        let Some(window) = self.plugin_window.as_ref() else {
            return;
        };
        let outcome = window.service_platform_events();
        if let Err(e) = outcome {
            self.set_error(format!("Editor window update failed: {e}"));
        }
    }

    fn service_plugin_run_loop(&mut self) {
        if self.plugin_window.is_none() {
            return;
        }
        let Some(audio) = self.audio.as_ref() else {
            return;
        };
        // `AudioHandle::try_lock`, not the raw `Mutex::try_lock`: the audio callback holds this
        // mutex for each block and blocking the UI thread behind it would stutter the app, so
        // losing the race and deferring to the next frame is fine — but a *poisoned* mutex is
        // permanent, and the raw try_lock treats it as failure, which would silently stop
        // servicing the editor for the rest of the session after any audio-thread panic. The
        // playback bridge deliberately keeps running through poison, so this must too.
        if let Some(mut plugin) = audio.try_lock() {
            plugin.service_run_loop();
        }
    }

    fn poll_plugin_parameter_changes(&mut self) {
        // Lock-free: the audio callback drains the plugin's editor parameter changes into a
        // ring (see poll_plugin_output_midi); we pop them here without locking.
        let changes = match &self.audio {
            Some(a) => a.drain_parameter_changes(),
            None => return,
        };
        if changes.is_empty() {
            return;
        }
        if let Some(plugin_info) = &mut self.plugin_info {
            if let Some(controller_info) = &mut plugin_info.controller_info {
                for (id, value) in changes {
                    if let Some(p) = controller_info.parameters.iter_mut().find(|p| p.id == id) {
                        p.current_value = value;
                    }
                }
            }
        }
    }

    /// Pull the latest output levels from the playing plugin and feed the VU meter
    /// (peak + peak-hold) caches that the Processing tab reads.
    /// Set the header status/error line, stamping it so it auto-clears after a few seconds.
    fn set_error(&mut self, msg: impl Into<String>) {
        self.last_error = Some(msg.into());
        self.last_error_time = Some(Instant::now());
    }

    /// Snapshot session state into `preferences` and save it to disk, but only when something
    /// changed — so a steady 60 fps UI doesn't rewrite the config file every frame.
    fn persist_session_if_changed(&mut self, ctx: &egui::Context) {
        // Quantize to whole points so sub-point jitter / DPI rounding during a resize doesn't
        // report "changed" every frame and rewrite the config file in a tight loop.
        let size = ctx.content_rect().size();
        let window_size = Some((size.x.round(), size.y.round()));
        let last_tab = Some(self.current_tab.clone());
        let last_midi_channel = Some(self.selected_midi_channel);
        // The loaded plugin path, so it can be auto-reloaded next launch. A plugin that failed to
        // load is deliberately not remembered — the next launch would just fail the same way.
        let last_loaded_plugin = self
            .loaded_plugin_path
            .clone()
            .or_else(|| self.preferences.last_loaded_plugin.clone());

        let changed = self.preferences.window_size != window_size
            || self.preferences.last_tab != last_tab
            || self.preferences.last_midi_channel != last_midi_channel
            || self.preferences.last_loaded_plugin != last_loaded_plugin;
        if !changed {
            return;
        }

        self.preferences.window_size = window_size;
        self.preferences.last_tab = last_tab;
        self.preferences.last_midi_channel = last_midi_channel;
        self.preferences.last_loaded_plugin = last_loaded_plugin;
        if let Err(e) = self.preferences.save() {
            // Don't spam the status line every frame; a console note is enough.
            eprintln!("Failed to persist session preferences: {e}");
        }
    }

    fn update_vu_meters(&mut self) {
        // Lock-free: the audio callback publishes per-channel peaks into atomics; we read the
        // max-since-last-frame here without locking (see poll_plugin_output_midi).
        let levels = match &self.audio {
            Some(a) => a.output_levels(),
            None => return,
        };

        let peak_left = levels.channels.first().map(|c| c.peak).unwrap_or(0.0);
        let peak_right = levels.channels.get(1).map(|c| c.peak).unwrap_or(peak_left);

        let now = Instant::now();
        if let Ok(mut m) = self.meter_left.lock() {
            m.push(peak_left, now);
        }
        if let Ok(mut m) = self.meter_right.lock() {
            m.push(peak_right, now);
        }
    }

    fn show_plugins_tab(&mut self, root_ui: &mut egui::Ui) {
        egui::CentralPanel::default().show_inside(root_ui, |ui| {
            ui.add_space(8.0);
            ui.heading("Available VST3 Plugins");
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label(format!("Found {} plugins", self.discovered_plugins.len()));
                if ui.button("Refresh").clicked() {
                    self.discovered_plugins =
                        discover_vst3_paths(&self.preferences.custom_plugin_paths);
                }

                // Add custom path button
                if ui.button("Add Folder...").clicked() {
                    self.start_file_dialog(
                        DialogKind::AddPluginFolder,
                        rfd::AsyncFileDialog::new()
                            .set_title("Select VST3 Plugin Folder")
                            .pick_folder(),
                    );
                }
            });

            ui.add_space(8.0);

            // Show custom plugin paths if any exist
            if !self.preferences.custom_plugin_paths.is_empty() {
                ui.collapsing("Custom Plugin Paths", |ui| {
                    let mut paths_to_remove = Vec::new();

                    for (idx, path) in self.preferences.custom_plugin_paths.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(path);
                            if ui.small_button("Remove").clicked() {
                                paths_to_remove.push(idx);
                            }
                        });
                    }

                    // Remove paths marked for deletion
                    for idx in paths_to_remove.into_iter().rev() {
                        self.preferences.custom_plugin_paths.remove(idx);
                        if let Err(e) = self.preferences.save() {
                            self.set_error(format!("Failed to save preferences: {e}"));
                        }
                        // Refresh plugin list
                        self.discovered_plugins =
                            discover_vst3_paths(&self.preferences.custom_plugin_paths);
                    }
                });

                ui.add_space(8.0);
            }

            // Plugin table
            self.show_plugins_table(ui);
        });
    }

    fn show_plugins_table(&mut self, ui: &mut egui::Ui) {
        use egui_extras::{Column, TableBuilder};

        TableBuilder::new(ui)
            .striped(true)
            .resizable(false)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center)) // Plugin Name
            .column(Column::remainder().at_least(200.0))
            .column(Column::remainder().at_least(300.0)) // Directory
            .column(Column::auto().at_least(80.0)) // Actions
            .header(20.0, |mut header| {
                header.col(|ui| {
                    ui.strong("Plugin Name");
                });
                header.col(|ui| {
                    ui.strong("Directory");
                });
                header.col(|ui| {
                    ui.strong("Actions");
                });
            })
            .body(|mut body| {
                for plugin_path in &self.discovered_plugins.clone() {
                    let plugin_name = get_plugin_name_from_path(plugin_path);
                    let directory = Path::new(plugin_path)
                        .parent()
                        .and_then(|p| p.to_str())
                        .unwrap_or("Unknown");
                    let row_state = plugin_row_state(
                        plugin_path,
                        self.loaded_plugin_path.as_deref(),
                        self.pending_load.as_ref().map(|p| p.path.as_str()),
                    );
                    let is_current = row_state == PluginRowState::Loaded;

                    // Check if this plugin is from a custom path
                    let is_custom = self
                        .preferences
                        .custom_plugin_paths
                        .iter()
                        .any(|custom_path| directory.starts_with(custom_path));

                    body.row(25.0, |mut row| {
                        // Plugin Name
                        row.col(|ui| {
                            let mut label = plugin_name.clone();
                            if is_current {
                                label = format!("[ACTIVE] {}", label);
                            }
                            if is_custom {
                                label = format!("{} [Custom]", label);
                            }

                            if is_current {
                                ui.colored_label(egui::Color32::GREEN, label);
                            } else if is_custom {
                                ui.colored_label(egui::Color32::from_rgb(100, 149, 237), label);
                            // Cornflower blue
                            } else {
                                ui.label(label);
                            }
                        });

                        // Directory
                        row.col(|ui| {
                            ui.label(plugin_path);
                        });

                        // Actions
                        row.col(|ui| match row_state {
                            PluginRowState::Loaded => {
                                ui.label("Current");
                            }
                            PluginRowState::Loading => {
                                ui.label("Loading…");
                            }
                            PluginRowState::Available => {
                                if ui.button("Load").clicked() {
                                    self.load_plugin(plugin_path.clone());
                                    // Switch to plugin tab after loading
                                    self.current_tab = Tab::Plugin;
                                }
                            }
                        });
                    });
                }
            });
    }

    fn show_plugin_tab(&mut self, root_ui: &mut egui::Ui) {
        // Left sidebar for plugin information
        egui::Panel::left("plugin_info_panel")
            .resizable(true)
            .default_size(300.0)
            .min_size(250.0)
            .max_size(500.0)
            .show_inside(root_ui, |ui| {
                ui.add_space(8.0);

                ui.heading("Plugin Information");
                ui.add_space(4.0);

                // Export the full plugin report (metadata + bus layout + parameters) as JSON.
                ui.add_enabled_ui(self.report_json.is_some(), |ui| {
                    if ui
                        .button("Copy JSON")
                        .on_hover_text(
                            "Copy this plugin's full report (metadata, buses, parameters) as JSON",
                        )
                        .clicked()
                    {
                        if let Some(json) = &self.report_json {
                            ui.ctx().copy_text(json.clone());
                        }
                    }
                });
                ui.add_space(4.0);

                // Save / load the loaded plugin's state as a preset. Enabled only while a
                // plugin is playing (state lives inside the AudioHandle's plugin). The JSON
                // PluginPreset is this library's portable format; .vstpreset is the standard
                // VST3 interchange format readable by other hosts.
                ui.add_enabled_ui(self.audio.is_some(), |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .button("Save Preset")
                            .on_hover_text("Save the current plugin state to a file")
                            .clicked()
                        {
                            self.save_preset_dialog();
                        }
                        if ui
                            .button("Load Preset")
                            .on_hover_text("Load a previously saved plugin state from a file")
                            .clicked()
                        {
                            self.load_preset_dialog();
                        }
                        if ui
                            .button("Export WAV")
                            .on_hover_text(
                                "Render the current plugin state offline to a WAV file \
                                 (4 s, held C3)",
                            )
                            .clicked()
                        {
                            self.export_wav_dialog();
                        }
                    });

                    // A/B compare: capture two state snapshots and toggle between them.
                    ui.horizontal(|ui| {
                        if ui
                            .button("Capture A")
                            .on_hover_text("Snapshot the current state into slot A")
                            .clicked()
                        {
                            self.capture_slot(AbSlot::A);
                        }
                        if ui
                            .button("Capture B")
                            .on_hover_text("Snapshot the current state into slot B")
                            .clicked()
                        {
                            self.capture_slot(AbSlot::B);
                        }
                        if ui
                            .add_enabled(self.slot_a.is_some(), egui::Button::new("Apply A"))
                            .on_hover_text("Apply slot A to the plugin")
                            .clicked()
                        {
                            self.apply_slot(AbSlot::A);
                        }
                        if ui
                            .add_enabled(self.slot_b.is_some(), egui::Button::new("Apply B"))
                            .on_hover_text("Apply slot B to the plugin")
                            .clicked()
                        {
                            self.apply_slot(AbSlot::B);
                        }
                        ui.label(match self.active_slot {
                            Some(AbSlot::A) => "Active: A",
                            Some(AbSlot::B) => "Active: B",
                            None => "Active: -",
                        });
                    });
                });
                ui.add_space(8.0);

                // Make the plugin information section scrollable
                egui::ScrollArea::vertical()
                    .id_salt("plugin_info_scroll")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        if let Some(plugin_info) = &self.plugin_info {
                            // Plugin identity summary — accurate library metadata.
                            let s = &plugin_info.summary;
                            ui.label(egui::RichText::new("Plugin").strong());
                            ui.add_space(2.0);
                            egui::Grid::new("plugin_summary_grid")
                                .num_columns(2)
                                .spacing([10.0, 4.0])
                                .show(ui, |ui| {
                                    let dash = |t: &str| {
                                        if t.is_empty() {
                                            "—".to_string()
                                        } else {
                                            t.to_string()
                                        }
                                    };
                                    ui.label("Name:");
                                    ui.label(&s.name);
                                    ui.end_row();
                                    ui.label("Vendor:");
                                    ui.label(&s.vendor);
                                    ui.end_row();
                                    ui.label("Version:");
                                    ui.label(dash(&s.version));
                                    ui.end_row();
                                    ui.label("Category:");
                                    ui.label(dash(&s.category));
                                    ui.end_row();
                                    ui.label("Audio I/O:");
                                    ui.label(format!(
                                        "{} in / {} out",
                                        s.audio_inputs, s.audio_outputs
                                    ));
                                    ui.end_row();
                                    let yn = |b: bool| if b { "yes" } else { "no" };
                                    ui.label("MIDI:");
                                    ui.label(format!(
                                        "in: {}   out: {}",
                                        yn(s.has_midi_input),
                                        yn(s.has_midi_output),
                                    ));
                                    ui.end_row();
                                    ui.label("Editor:");
                                    ui.label(yn(s.has_gui));
                                    ui.end_row();
                                    ui.label("UID:");
                                    ui.label(egui::RichText::new(&s.uid).monospace().small());
                                    ui.end_row();
                                });
                            ui.add_space(8.0);

                            // Factory Information - collapsible
                            egui::CollapsingHeader::new("Factory Information")
                                .id_salt("factory_info_header")
                                .show(ui, |ui| {
                                    ui.add_space(4.0);
                                    egui::Grid::new("factory_info_grid")
                                        .num_columns(2)
                                        .spacing([10.0, 4.0])
                                        .show(ui, |ui| {
                                            ui.label("Vendor:");
                                            ui.label(&plugin_info.factory_info.vendor);
                                            ui.end_row();

                                            ui.label("URL:");
                                            ui.label(&plugin_info.factory_info.url);
                                            ui.end_row();

                                            ui.label("Email:");
                                            ui.label(&plugin_info.factory_info.email);
                                            ui.end_row();

                                            ui.label("Flags:");
                                            ui.label(format!(
                                                "0x{:x}",
                                                plugin_info.factory_info.flags
                                            ));
                                            ui.end_row();
                                        });
                                    ui.add_space(4.0);
                                });

                            ui.add_space(8.0);

                            // Plugin Classes - collapsible
                            ui.collapsing("Plugin Classes", |ui| {
                                if plugin_info.classes.is_empty() {
                                    ui.label("No classes found.");
                                } else {
                                    for (i, class) in plugin_info.classes.iter().enumerate() {
                                        ui.group(|ui| {
                                            ui.strong(format!("Class {}: {}", i, class.name));
                                            ui.separator();
                                            egui::Grid::new(format!("class_grid_{}", i))
                                                .num_columns(2)
                                                .spacing([10.0, 2.0])
                                                .show(ui, |ui| {
                                                    ui.label("Category:");
                                                    ui.label(&class.category);
                                                    ui.end_row();

                                                    ui.label("Flags:");
                                                    ui.label(format!("0x{:x}", class.cardinality));
                                                    ui.end_row();
                                                });
                                        });
                                        ui.add_space(4.0);
                                    }
                                }
                                ui.add_space(4.0);
                            });

                            ui.add_space(8.0);

                            // Component Information - collapsible
                            if let Some(ref info) = plugin_info.component_info {
                                egui::CollapsingHeader::new("Component Information")
                                    .id_salt("component_info_header")
                                    .show(ui, |ui| {
                                        ui.strong("Bus Counts");
                                        egui::Grid::new("component_bus_counts_grid")
                                            .num_columns(2)
                                            .spacing([10.0, 4.0])
                                            .show(ui, |ui| {
                                                ui.label("Audio Inputs:");
                                                ui.label(info.audio_inputs.len().to_string());
                                                ui.end_row();

                                                ui.label("Audio Outputs:");
                                                ui.label(info.audio_outputs.len().to_string());
                                                ui.end_row();

                                                ui.label("Event Inputs:");
                                                ui.label(info.event_inputs.len().to_string());
                                                ui.end_row();

                                                ui.label("Event Outputs:");
                                                ui.label(info.event_outputs.len().to_string());
                                                ui.end_row();
                                            });

                                        ui.add_space(8.0);

                                        if !info.audio_inputs.is_empty() {
                                            ui.strong("Audio Inputs");
                                            for bus in info.audio_inputs.iter() {
                                                ui.label(format!(
                                                    "  {} - {} channels",
                                                    bus.name, bus.channel_count
                                                ));
                                            }
                                            ui.add_space(4.0);
                                        }

                                        if !info.audio_outputs.is_empty() {
                                            ui.strong("Audio Outputs");
                                            for bus in info.audio_outputs.iter() {
                                                ui.label(format!(
                                                    "  {} - {} channels",
                                                    bus.name, bus.channel_count
                                                ));
                                            }
                                            ui.add_space(4.0);
                                        }

                                        ui.add_space(4.0);
                                    });
                            }

                            // GUI Information - collapsible
                            egui::CollapsingHeader::new("GUI Information")
                                .id_salt("gui_info_header")
                                .show(ui, |ui| {
                                    ui.add_space(4.0);
                                    egui::Grid::new("gui_information_grid")
                                        .num_columns(2)
                                        .spacing([10.0, 4.0])
                                        .show(ui, |ui| {
                                            ui.label("Has GUI:");
                                            if plugin_info.has_gui {
                                                ui.colored_label(egui::Color32::GREEN, "Yes");
                                            } else {
                                                ui.colored_label(egui::Color32::GRAY, "No");
                                            }
                                            ui.end_row();

                                            if let Some((width, height)) = plugin_info.gui_size {
                                                ui.label("GUI Size:");
                                                ui.label(format!("{}x{}", width, height));
                                                ui.end_row();
                                            }
                                        });
                                    ui.add_space(4.0);
                                });
                        } else {
                            ui.vertical_centered(|ui| {
                                ui.add_space(50.0);
                                ui.label("No plugin loaded");
                                ui.add_space(10.0);
                                ui.label("Load a VST3 plugin to view its information");
                            });
                        }
                    });
            });

        // Central panel for parameters
        egui::CentralPanel::default().show_inside(root_ui, |ui| {
            ui.add_space(8.0);
            ui.heading("Parameter Control");
            ui.add_space(8.0);

            // Clone the plugin info to avoid borrowing issues
            let plugin_info_clone = self.plugin_info.clone();

            if let Some(plugin_info) = plugin_info_clone {
                if let Some(ref info) = plugin_info.controller_info {
                    // Get filtered parameters first
                    let filtered_params = self.get_filtered_parameters(&info.parameters);

                    // Parameter editor (shown prominently at top when selected)
                    if let Some(selected_index) = self.selected_parameter {
                        if let Some((_, selected_param)) = filtered_params
                            .iter()
                            .find(|(idx, _)| *idx == selected_index)
                        {
                            ui.group(|ui| {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.heading("Parameter Editor");
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.button("Close").clicked() {
                                                self.selected_parameter = None;
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                ui.add_space(4.0);
                                self.show_parameter_editor(ui, selected_param);
                                ui.add_space(8.0);
                            });
                            ui.add_space(8.0);
                        }
                    }

                    // Control panel
                    ui.group(|ui| {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            // Stats
                            ui.vertical(|ui| {
                                ui.strong(format!("{} Parameters Total", info.parameter_count));
                                if filtered_params.len() != info.parameters.len() {
                                    ui.label(format!("{} Filtered", filtered_params.len()));
                                }
                            });

                            ui.separator();

                            // Actions
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    if ui.button("Refresh Values").clicked() {
                                        if let Err(e) = self.refresh_parameter_values() {
                                            self.set_error(format!(
                                                "Failed to refresh parameters: {e}"
                                            ));
                                        }
                                    }
                                });
                            });
                        });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Search and filter controls
                        ui.horizontal(|ui| {
                            ui.label("Search:");
                            let search_response =
                                ui.text_edit_singleline(&mut self.parameter_search);
                            if search_response.changed() {
                                self.current_page = 0;
                                self.table_scroll_to_selected = true;
                            }

                            if ui.button("Clear").clicked() {
                                self.parameter_search.clear();
                                self.current_page = 0;
                            }

                            ui.separator();

                            ui.label("Filter:");
                            let filter_changed = egui::ComboBox::from_label("")
                                .selected_text(format!("{:?}", self.parameter_filter))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.parameter_filter,
                                        ParameterFilter::All,
                                        "All Parameters",
                                    )
                                    .clicked()
                                        || ui
                                            .selectable_value(
                                                &mut self.parameter_filter,
                                                ParameterFilter::Writable,
                                                "Writable Only",
                                            )
                                            .clicked()
                                        || ui
                                            .selectable_value(
                                                &mut self.parameter_filter,
                                                ParameterFilter::ReadOnly,
                                                "Read-Only",
                                            )
                                            .clicked()
                                        || ui
                                            .selectable_value(
                                                &mut self.parameter_filter,
                                                ParameterFilter::HasSteps,
                                                "Has Steps",
                                            )
                                            .clicked()
                                        || ui
                                            .selectable_value(
                                                &mut self.parameter_filter,
                                                ParameterFilter::HasUnits,
                                                "Has Units",
                                            )
                                            .clicked()
                                })
                                .inner
                                .unwrap_or(false);

                            if filter_changed {
                                self.current_page = 0;
                            }

                            let modified_changed =
                                ui.checkbox(&mut self.show_only_modified, "Modified Only");
                            if modified_changed.changed() {
                                self.current_page = 0;
                            }
                        });
                        ui.add_space(4.0);
                    });

                    ui.add_space(8.0);

                    // Pagination and table
                    if !filtered_params.is_empty() {
                        // The filtered set can shrink under the view (a Reset drops a parameter
                        // out of "Modified Only", a search narrows), so re-clamp before laying
                        // the page out rather than rendering an empty page past the end.
                        self.current_page = clamp_page(
                            self.current_page,
                            filtered_params.len(),
                            self.items_per_page,
                        );
                        let total_pages = filtered_params.len().div_ceil(self.items_per_page);
                        let start_idx = self.current_page * self.items_per_page;
                        let end_idx = (start_idx + self.items_per_page).min(filtered_params.len());

                        // Pagination controls
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "Page {} of {} - Showing {}-{} of {} parameters",
                                    self.current_page + 1,
                                    total_pages,
                                    start_idx + 1,
                                    end_idx,
                                    filtered_params.len()
                                ));

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // Items per page
                                        egui::ComboBox::from_label("Items per page")
                                            .selected_text(self.items_per_page.to_string())
                                            .show_ui(ui, |ui| {
                                                for &size in &[25, 50, 100, 200] {
                                                    if ui
                                                        .selectable_value(
                                                            &mut self.items_per_page,
                                                            size,
                                                            size.to_string(),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.current_page = 0;
                                                    }
                                                }
                                            });

                                        ui.separator();

                                        // Navigation
                                        ui.add_enabled_ui(
                                            self.current_page + 1 < total_pages,
                                            |ui| {
                                                if ui.button("Next >>").clicked() {
                                                    self.current_page += 1;
                                                }
                                            },
                                        );

                                        ui.add_enabled_ui(self.current_page > 0, |ui| {
                                            if ui.button("<< Previous").clicked() {
                                                self.current_page -= 1;
                                            }
                                        });
                                    },
                                );
                            });
                        });

                        ui.add_space(8.0);

                        // Get current page parameters
                        let page_params: Vec<_> = filtered_params
                            .iter()
                            .skip(start_idx)
                            .take(self.items_per_page)
                            .cloned()
                            .collect();

                        self.show_parameter_table(ui, &page_params);
                    } else if !info.parameters.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(50.0);
                            ui.label("No parameters match the current filter criteria.");
                            ui.add_space(10.0);
                            ui.label("Try adjusting your search or filter settings.");
                        });
                    } else {
                        ui.vertical_centered(|ui| {
                            ui.add_space(50.0);
                            ui.label("No parameters found");
                        });
                    }
                } else {
                    ui.vertical_centered(|ui| {
                        ui.add_space(50.0);
                        ui.label("No controller information available");
                    });
                }
            } else {
                ui.vertical_centered(|ui| {
                    ui.add_space(100.0);
                    ui.heading("VST3 Plugin Inspector");
                    ui.add_space(20.0);
                    ui.label("Load a VST3 plugin to begin inspection");
                });
            }
        });
    }

    fn show_parameter_table(
        &mut self,
        ui: &mut egui::Ui,
        filtered_params: &[(usize, &ParameterInfo)],
    ) {
        use egui_extras::{Column, TableBuilder};

        TableBuilder::new(ui)
            .striped(true)
            .resizable(false)
            .animate_scrolling(false)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::auto().at_least(40.0)) // Index
            .column(Column::auto().at_least(60.0)) // ID
            .column(Column::remainder().at_least(180.0)) // Title
            .column(Column::auto().at_least(150.0)) // Current Value (Slider)
            .column(Column::auto().at_least(70.0)) // Default
            .column(Column::auto().at_least(50.0)) // Units
            .column(Column::auto().at_least(50.0)) // Steps
            .column(Column::auto().at_least(80.0)) // Actions
            .header(20.0, |mut header| {
                header.col(|ui| {
                    ui.strong("Index");
                });
                header.col(|ui| {
                    ui.strong("ID");
                });
                header.col(|ui| {
                    ui.strong("Parameter Name");
                });
                header.col(|ui| {
                    ui.strong("Value");
                });
                header.col(|ui| {
                    ui.strong("Default");
                });
                header.col(|ui| {
                    ui.strong("Units");
                });
                header.col(|ui| {
                    ui.strong("Steps");
                });
                header.col(|ui| {
                    ui.strong("Actions");
                });
            })
            .body(|mut body| {
                for (original_index, param) in filtered_params {
                    let is_selected = self.selected_parameter == Some(*original_index);
                    let is_modified =
                        (param.current_value - param.default_normalized_value).abs() > 0.001;
                    let is_read_only = (param.flags & 0x1) != 0;

                    body.row(30.0, |mut row| {
                        // Index
                        row.col(|ui| {
                            if is_selected {
                                ui.colored_label(
                                    egui::Color32::YELLOW,
                                    format!("> {}", original_index),
                                );
                            } else {
                                ui.label(original_index.to_string());
                            }
                        });

                        // ID
                        row.col(|ui| {
                            ui.label(param.id.to_string());
                        });

                        // Title
                        row.col(|ui| {
                            if is_modified {
                                ui.colored_label(egui::Color32::LIGHT_GREEN, &param.title);
                            } else {
                                ui.label(&param.title);
                            }
                        });

                        // Current Value - Inline Editor
                        row.col(|ui| {
                            if is_read_only {
                                // Read-only parameters - just show the value
                                ui.add_enabled(false, |ui: &mut egui::Ui| {
                                    ui.label(format!("{:.3}", param.current_value))
                                });
                            } else {
                                // Editable parameters - show slider or drag value
                                let mut new_value = param.current_value as f32;
                                let step_size = if param.step_count > 0 {
                                    1.0 / param.step_count as f32
                                } else {
                                    0.001
                                };

                                let is_being_edited = self.parameter_being_edited == Some(param.id);

                                ui.horizontal(|ui| {
                                    let _response =
                                        if param.step_count > 0 && param.step_count <= 10 {
                                            // For parameters with few steps, use a combo box
                                            let current_step = (param.current_value
                                                * param.step_count as f64)
                                                .round()
                                                as i32;
                                            let mut selected_step = current_step;

                                            let combo_response = egui::ComboBox::from_id_salt(
                                                format!("param_{}", param.id),
                                            )
                                            .selected_text(format!("{}", current_step))
                                            .width(60.0)
                                            .show_ui(ui, |ui| {
                                                let mut changed = false;
                                                for step in 0..=param.step_count {
                                                    if ui
                                                        .selectable_value(
                                                            &mut selected_step,
                                                            step,
                                                            format!("{}", step),
                                                        )
                                                        .clicked()
                                                    {
                                                        changed = true;
                                                    }
                                                }
                                                changed
                                            });

                                            if combo_response.inner.unwrap_or(false) {
                                                new_value =
                                                    selected_step as f32 / param.step_count as f32;
                                                // A combo box commits the whole edit on click —
                                                // nothing is left in flight to highlight.
                                                self.parameter_being_edited = None;
                                                if let Err(e) = self
                                                    .set_parameter_value(param.id, new_value as f64)
                                                {
                                                    self.set_error(format!(
                                                        "Failed to set parameter: {e}"
                                                    ));
                                                }
                                            }
                                            combo_response.response
                                        } else {
                                            // For continuous parameters, use a compact slider
                                            let slider_response = ui.add_sized(
                                                [100.0, 20.0],
                                                egui::Slider::new(&mut new_value, 0.0..=1.0)
                                                    .step_by(step_size as f64)
                                                    .show_value(false),
                                            );

                                            if slider_response.changed() {
                                                self.parameter_being_edited = Some(param.id);
                                                if let Err(e) = self
                                                    .set_parameter_value(param.id, new_value as f64)
                                                {
                                                    self.set_error(format!(
                                                        "Failed to set parameter: {e}"
                                                    ));
                                                }
                                            }

                                            // The highlight marks an edit in progress, which only
                                            // a live drag is. Anything else — the pointer
                                            // released, a keyboard-committed change — leaves
                                            // nothing in flight.
                                            if !slider_response.dragged()
                                                && self.parameter_being_edited == Some(param.id)
                                            {
                                                self.parameter_being_edited = None;
                                            }

                                            slider_response
                                        };

                                    // Show numeric value with enhanced visual feedback
                                    let color = if is_being_edited {
                                        egui::Color32::YELLOW
                                    } else if is_modified {
                                        egui::Color32::LIGHT_GREEN
                                    } else {
                                        ui.style().visuals.text_color()
                                    };
                                    ui.colored_label(color, format!("{:.3}", param.current_value));
                                });
                            }
                        });

                        // Default Value
                        row.col(|ui| {
                            ui.label(format!("{:.3}", param.default_normalized_value));
                        });

                        // Units
                        row.col(|ui| {
                            ui.label(&param.units);
                        });

                        // Steps
                        row.col(|ui| {
                            if param.step_count > 0 {
                                ui.label(param.step_count.to_string());
                            } else {
                                ui.label("∞");
                            }
                        });

                        // Actions
                        row.col(|ui| {
                            ui.horizontal(|ui| {
                                if is_modified
                                    && ui
                                        .small_button("Reset")
                                        .on_hover_text("Reset to default")
                                        .clicked()
                                {
                                    if let Err(e) = self.set_parameter_value(
                                        param.id,
                                        param.default_normalized_value,
                                    ) {
                                        self.set_error(format!("Failed to reset parameter: {e}"));
                                    }
                                }

                                if ui
                                    .small_button("Edit")
                                    .on_hover_text("Show detailed editor")
                                    .clicked()
                                {
                                    self.selected_parameter = Some(*original_index);
                                    self.table_scroll_to_selected = true;
                                }
                            });
                        });
                    });
                }
            });
    }

    fn show_parameter_editor(&mut self, ui: &mut egui::Ui, param: &ParameterInfo) {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.strong(format!("Editing: {}", param.title));
                    ui.label(format!("ID: {} | Range: 0.0 - 1.0", param.id));
                    if !param.units.is_empty() {
                        ui.label(format!("Units: {}", param.units));
                    }
                });

                ui.separator();

                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label("Value:");

                        let mut new_value = param.current_value as f32;
                        let step_size = if param.step_count > 0 {
                            1.0 / param.step_count as f32
                        } else {
                            0.001
                        };

                        let slider_response = ui.add(
                            egui::Slider::new(&mut new_value, 0.0..=1.0)
                                .step_by(step_size as f64)
                                .show_value(true),
                        );

                        if slider_response.changed() {
                            if let Err(e) = self.set_parameter_value(param.id, new_value as f64) {
                                self.set_error(format!("Failed to set parameter: {e}"));
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        if ui.button("Reset to Default").clicked() {
                            if let Err(e) =
                                self.set_parameter_value(param.id, param.default_normalized_value)
                            {
                                self.set_error(format!("Failed to reset parameter: {e}"));
                            }
                        }

                        if ui.button("Set to 0.0").clicked() {
                            if let Err(e) = self.set_parameter_value(param.id, 0.0) {
                                self.set_error(format!("Failed to set parameter: {e}"));
                            }
                        }

                        if ui.button("Set to 1.0").clicked() {
                            if let Err(e) = self.set_parameter_value(param.id, 1.0) {
                                self.set_error(format!("Failed to set parameter: {e}"));
                            }
                        }

                        if ui.button("Close Editor").clicked() {
                            self.selected_parameter = None;
                        }
                    });
                });
            });
        });
    }

    fn show_processing_tab(&mut self, root_ui: &mut egui::Ui) {
        egui::CentralPanel::default().show_inside(root_ui, |ui| {
            ui.add_space(8.0);
            ui.heading("Audio & MIDI Processing");
            ui.add_space(8.0);

            if self.plugin_info.is_none() {
                ui.label("No plugin loaded. Please load a plugin first.");
                return;
            }

            // Scroll the (long) Processing content so it never clips on a short window.
            egui::ScrollArea::vertical()
                .id_salt("processing_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Processing controls
                    ui.horizontal(|ui| {
                        ui.label("Processing State:");
                        if self.is_processing {
                            ui.colored_label(egui::Color32::GREEN, "Active");
                            if ui.button("Stop Processing").clicked() {
                                self.stop_processing();
                            }
                        } else {
                            ui.colored_label(egui::Color32::RED, "Stopped");
                            if ui.button("Start Processing").clicked() {
                                if let Err(e) = self.start_processing() {
                                    self.set_error(format!("Failed to start processing: {e}"));
                                }
                            }
                        }
                    });

                    ui.separator();

                    // Audio Output — the library opens the default device and starts the audio
                    // stream as part of `Vst3Host::play()`, so "running" simply means a plugin
                    // is loaded and playing.
                    ui.horizontal(|ui| {
                        ui.label("Audio Output:");
                        if self.audio.is_some() {
                            ui.colored_label(egui::Color32::GREEN, "Running");
                        } else {
                            ui.colored_label(egui::Color32::RED, "Not running (no plugin loaded)");
                        }
                    });

                    // Audio settings — these reflect the host configuration chosen at startup.
                    // The library fixes sample rate / block size when the host is built, so these
                    // are shown for reference and apply to subsequently loaded plugins.
                    ui.horizontal(|ui| {
                        ui.label("Sample Rate:");
                        let sample_rates = [44100.0, 48000.0, 88200.0, 96000.0, 176400.0, 192000.0];
                        let current_rate_text = format!("{} Hz", self.sample_rate as u32);
                        egui::ComboBox::from_id_salt("sample_rate_selector")
                            .selected_text(&current_rate_text)
                            .show_ui(ui, |ui| {
                                for &rate in &sample_rates {
                                    let rate_text = format!("{} Hz", rate as u32);
                                    ui.selectable_value(&mut self.sample_rate, rate, &rate_text);
                                }
                            });

                        ui.separator();
                        ui.label("Block Size:");
                        let block_sizes = [64, 128, 256, 512, 1024, 2048, 4096];
                        let current_block_text = format!("{} samples", self.block_size);
                        egui::ComboBox::from_id_salt("block_size_selector")
                            .selected_text(&current_block_text)
                            .show_ui(ui, |ui| {
                                for &size in &block_sizes {
                                    let size_text = format!("{} samples", size);
                                    ui.selectable_value(&mut self.block_size, size, &size_text);
                                }
                            });
                    });

                    ui.separator();
                    ui.add_space(8.0);

                    // VU Meter and Panic Controls
                    ui.heading("Audio Monitoring & Safety");
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        // VU Meter
                        ui.group(|ui| {
                            ui.label("Output Levels (VU Meter):");

                            let (peak_left, peak_hold_left) = {
                                let m = self.meter_left.lock().unwrap();
                                (m.level(), m.peak_hold())
                            };
                            let (peak_right, peak_hold_right) = {
                                let m = self.meter_right.lock().unwrap();
                                (m.level(), m.peak_hold())
                            };

                            // Convert to dB
                            const MIN_DB: f32 = -60.0;
                            const SILENCE_THRESHOLD: f32 = 0.00001; // -100 dB

                            let db_left = if peak_left > SILENCE_THRESHOLD {
                                (20.0 * peak_left.log10()).max(MIN_DB)
                            } else {
                                f32::NEG_INFINITY
                            };
                            let db_right = if peak_right > SILENCE_THRESHOLD {
                                (20.0 * peak_right.log10()).max(MIN_DB)
                            } else {
                                f32::NEG_INFINITY
                            };

                            let db_hold_left = if peak_hold_left > SILENCE_THRESHOLD {
                                (20.0 * peak_hold_left.log10()).max(MIN_DB)
                            } else {
                                f32::NEG_INFINITY
                            };
                            let db_hold_right = if peak_hold_right > SILENCE_THRESHOLD {
                                (20.0 * peak_hold_right.log10()).max(MIN_DB)
                            } else {
                                f32::NEG_INFINITY
                            };

                            ui.vertical(|ui| {
                                // Left channel
                                ui.horizontal(|ui| {
                                    ui.label("L:");
                                    let color = if db_left > -3.0 {
                                        egui::Color32::RED // Clipping warning
                                    } else if db_left > -12.0 {
                                        egui::Color32::YELLOW
                                    } else {
                                        egui::Color32::GREEN
                                    };

                                    // VU meter bar with peak hold indicator
                                    let bar_value = if db_left.is_finite() {
                                        ((db_left - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };

                                    // Calculate peak hold position
                                    let hold_value = if db_hold_left.is_finite() {
                                        ((db_hold_left - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };

                                    // Draw the VU meter bar (responsive width, leaving room
                                    // for the trailing dB readout).
                                    let bar_width =
                                        (ui.available_width() - 80.0).clamp(120.0, 360.0);
                                    let bar_rect = ui
                                        .add(
                                            egui::ProgressBar::new(bar_value)
                                                .desired_width(bar_width)
                                                .fill(color),
                                        )
                                        .rect;

                                    // Draw peak hold indicator as a vertical line
                                    if hold_value > 0.0 {
                                        let hold_x =
                                            bar_rect.left() + hold_value * bar_rect.width();
                                        ui.painter().vline(
                                            hold_x,
                                            bar_rect.y_range(),
                                            egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                                        );
                                    }

                                    let db_text = if db_left.is_finite() {
                                        format!("{:.1} dB", db_left)
                                    } else {
                                        "-∞ dB".to_string()
                                    };
                                    ui.colored_label(color, db_text);
                                });

                                // Right channel
                                ui.horizontal(|ui| {
                                    ui.label("R:");
                                    let color = if db_right > -3.0 {
                                        egui::Color32::RED // Clipping warning
                                    } else if db_right > -12.0 {
                                        egui::Color32::YELLOW
                                    } else {
                                        egui::Color32::GREEN
                                    };

                                    // VU meter bar with peak hold indicator
                                    let bar_value = if db_right.is_finite() {
                                        ((db_right - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };

                                    // Calculate peak hold position
                                    let hold_value = if db_hold_right.is_finite() {
                                        ((db_hold_right - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };

                                    // Draw the VU meter bar (responsive width, leaving room
                                    // for the trailing dB readout).
                                    let bar_width =
                                        (ui.available_width() - 80.0).clamp(120.0, 360.0);
                                    let bar_rect = ui
                                        .add(
                                            egui::ProgressBar::new(bar_value)
                                                .desired_width(bar_width)
                                                .fill(color),
                                        )
                                        .rect;

                                    // Draw peak hold indicator as a vertical line
                                    if hold_value > 0.0 {
                                        let hold_x =
                                            bar_rect.left() + hold_value * bar_rect.width();
                                        ui.painter().vline(
                                            hold_x,
                                            bar_rect.y_range(),
                                            egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                                        );
                                    }

                                    let db_text = if db_right.is_finite() {
                                        format!("{:.1} dB", db_right)
                                    } else {
                                        "-∞ dB".to_string()
                                    };
                                    ui.colored_label(color, db_text);
                                });
                            });
                        });

                        ui.add_space(20.0);

                        // Panic buttons
                        ui.vertical(|ui| {
                            ui.label("Emergency Controls:");

                            if ui.button("MIDI Panic").clicked() {
                                self.send_midi_panic();
                            }

                            if ui.button("Audio Panic").clicked() {
                                self.audio_panic();
                            }
                        });
                    });

                    ui.separator();
                    ui.add_space(8.0);

                    // MIDI Testing
                    ui.heading("MIDI Testing");
                    ui.add_space(8.0);

                    // Virtual keyboard
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label("Virtual MIDI Keyboard:");

                            // MIDI channel selector
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    // Create channel options
                                    let channel_names: Vec<String> =
                                        (1..=16).map(|ch| format!("Channel {}", ch)).collect();
                                    let selected_text =
                                        &channel_names[self.selected_midi_channel as usize];

                                    egui::ComboBox::from_label("MIDI Channel")
                                        .selected_text(selected_text)
                                        .show_ui(ui, |ui| {
                                            for (idx, channel_name) in
                                                channel_names.iter().enumerate()
                                            {
                                                ui.selectable_value(
                                                    &mut self.selected_midi_channel,
                                                    idx as i16,
                                                    channel_name,
                                                );
                                            }
                                        });
                                },
                            );
                        });

                        ui.add_space(4.0);
                        // The keyboard is wider than most windows; scroll it horizontally
                        // rather than forcing the whole window wide.
                        egui::ScrollArea::horizontal()
                            .id_salt("piano_scroll")
                            .show(ui, |ui| {
                                self.draw_piano_keyboard(ui);
                            });
                    });

                    ui.separator();
                    ui.add_space(8.0);

                    // Bus information
                    if let Some(info) = &self.plugin_info {
                        if let Some(comp_info) = &info.component_info {
                            egui::CollapsingHeader::new("Audio & Event Buses")
                                .id_salt("buses_section")
                                .show(ui, |ui| {
                                    ui.heading("Audio Buses");

                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label("Input Buses:");
                                            for (i, bus) in
                                                comp_info.audio_inputs.iter().enumerate()
                                            {
                                                ui.label(format!(
                                                    "  {} [{}]: {} channels",
                                                    i, bus.name, bus.channel_count
                                                ));
                                            }
                                            if comp_info.audio_inputs.is_empty() {
                                                ui.label("  None");
                                            }
                                        });

                                        ui.separator();

                                        ui.vertical(|ui| {
                                            ui.label("Output Buses:");
                                            for (i, bus) in
                                                comp_info.audio_outputs.iter().enumerate()
                                            {
                                                ui.label(format!(
                                                    "  {} [{}]: {} channels",
                                                    i, bus.name, bus.channel_count
                                                ));
                                            }
                                            if comp_info.audio_outputs.is_empty() {
                                                ui.label("  None");
                                            }
                                        });
                                    });

                                    ui.add_space(8.0);

                                    ui.heading("Event Buses");

                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label("Event Input Buses:");
                                            for (i, bus) in
                                                comp_info.event_inputs.iter().enumerate()
                                            {
                                                ui.label(format!(
                                                    "  {} [{}]: {} channels",
                                                    i, bus.name, bus.channel_count
                                                ));
                                            }
                                            if comp_info.event_inputs.is_empty() {
                                                ui.label("  None");
                                            }
                                        });

                                        ui.separator();

                                        ui.vertical(|ui| {
                                            ui.label("Event Output Buses:");
                                            for (i, bus) in
                                                comp_info.event_outputs.iter().enumerate()
                                            {
                                                ui.label(format!(
                                                    "  {} [{}]: {} channels",
                                                    i, bus.name, bus.channel_count
                                                ));
                                            }
                                            if comp_info.event_outputs.is_empty() {
                                                ui.label("  None");
                                            }
                                        });
                                    });
                                }); // buses_section
                        }
                    }

                    ui.add_space(8.0);
                    // Collapse the secondary tooling so the page isn't one long scroll.
                    egui::CollapsingHeader::new("Parameter Automation")
                        .id_salt("automation_section")
                        .show(ui, |ui| self.show_automation_demo(ui));

                    egui::CollapsingHeader::new("MIDI File Player")
                        .id_salt("midi_file_section")
                        .show(ui, |ui| self.show_midi_file_player(ui));

                    egui::CollapsingHeader::new("MIDI Input Device")
                        .id_salt("midi_input_section")
                        .default_open(true)
                        .show(ui, |ui| self.show_midi_input_device(ui));
                }); // processing_scroll
        });
    }

    /// Live hardware MIDI input: pick a connected controller and forward its MIDI to the plugin.
    fn show_midi_input_device(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.label(egui::RichText::new("MIDI Input Device").strong());
            ui.horizontal(|ui| {
                let current = self
                    .midi_input
                    .connected_port()
                    .unwrap_or("None")
                    .to_string();
                // The port to connect to, resolved after the combo closes so the connection is
                // made against a fresh enumeration rather than this cached list.
                let mut requested: Option<String> = None;
                egui::ComboBox::from_id_salt("midi_input_port")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(!self.midi_input.is_connected(), "None")
                            .clicked()
                        {
                            self.midi_input.disconnect();
                        }
                        for name in &self.midi_input_ports {
                            let selected = self.midi_input.connected_port() == Some(name.as_str());
                            if ui.selectable_label(selected, name).clicked() {
                                requested = Some(name.clone());
                            }
                        }
                    });
                if let Some(name) = requested {
                    self.connect_midi_input(&name);
                }
                if ui.button("Refresh").clicked() {
                    self.midi_input_ports = MidiInputState::list_ports();
                }
                if self.midi_input_ports.is_empty() {
                    ui.label("(no MIDI inputs found)");
                }
            });
            if self.midi_input.is_connected() && self.audio.is_none() {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    "Load a plugin to hear incoming MIDI.",
                );
            }
        });
    }

    /// Bind the hardware MIDI input port called `name` and refresh the cached port list, so the
    /// dropdown reflects whatever was plugged in or unplugged since it was last enumerated.
    fn connect_midi_input(&mut self, name: &str) {
        let result = self.midi_input.connect_by_name(name);
        self.midi_input_ports = MidiInputState::list_ports();
        match result {
            // Report the port the connection actually landed on, not the one clicked.
            Ok(()) => {
                let connected = self.midi_input.connected_port().unwrap_or(name).to_string();
                self.set_error(format!("Listening to MIDI: {connected}"));
            }
            Err(e) => self.set_error(format!("MIDI input: {e}")),
        }
    }

    /// Log a forwarded hardware-MIDI event into the monitor as Input.
    fn log_incoming_midi(&self, ev: vst3_host::midi::MidiEvent) {
        use vst3_host::midi::MidiEvent as Ev;
        let (ty, ch, d1, d2): (u16, u8, u8, u8) = match ev {
            Ev::NoteOn {
                channel,
                note,
                velocity,
            } => (0, channel.as_index(), note, velocity),
            Ev::NoteOff {
                channel,
                note,
                velocity,
            } => (1, channel.as_index(), note, velocity),
            Ev::PolyAftertouch {
                channel,
                note,
                pressure,
            } => (2, channel.as_index(), note, pressure),
            Ev::ControlChange {
                channel,
                controller,
                value,
            } => (3, channel.as_index(), controller, value),
            Ev::ProgramChange { channel, program } => (4, channel.as_index(), program, 0),
            Ev::ChannelAftertouch { channel, pressure } => (5, channel.as_index(), pressure, 0),
            Ev::PitchBend { channel, value } => (
                6,
                channel.as_index(),
                (value & 0x7F) as u8,
                ((value >> 7) & 0x7F) as u8,
            ),
            _ => return,
        };
        self.log_midi_event(MidiDirection::Input, ty, ch, d1, d2);
    }

    /// Start a native file dialog for `kind`, unless one is already on screen.
    fn start_file_dialog(
        &mut self,
        kind: DialogKind,
        future: impl Future<Output = Option<rfd::FileHandle>> + 'static,
    ) {
        if self.pending_dialog.is_some() {
            return;
        }
        self.pending_dialog = Some(PendingFileDialog {
            kind,
            future: Box::pin(future),
        });
    }

    /// Poll the file dialog on screen and, once the user has answered it, run the action that
    /// opened it. Cheap while the dialog is up: one poll of a future that is waiting on a
    /// completion callback.
    fn poll_file_dialog(&mut self) {
        let Some(pending) = self.pending_dialog.as_mut() else {
            return;
        };
        // No waker needed: the app repaints unconditionally, so the dialog is polled every frame.
        let chosen = match pending
            .future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Pending => return,
            Poll::Ready(handle) => handle.map(|h| h.path().to_path_buf()),
        };

        let kind = self.pending_dialog.take().expect("checked above").kind;
        let Some(path) = chosen else {
            return; // user cancelled
        };
        match kind {
            DialogKind::AddPluginFolder => self.add_plugin_folder(path),
            DialogKind::LoadMidiFile => self.load_midi_file(&path),
            DialogKind::SavePreset => self.save_preset_to(&path),
            DialogKind::LoadPreset => self.load_preset_from(&path),
            DialogKind::ExportWav => self.export_wav_to(&path),
        }
    }

    /// Add a folder to the plugin scan paths and re-run discovery.
    fn add_plugin_folder(&mut self, folder: PathBuf) {
        let folder_path = folder.to_string_lossy().to_string();
        if self.preferences.custom_plugin_paths.contains(&folder_path) {
            return;
        }
        self.preferences.custom_plugin_paths.push(folder_path);
        if let Err(e) = self.preferences.save() {
            self.set_error(format!("Failed to save preferences: {e}"));
        }
        self.discovered_plugins = discover_vst3_paths(&self.preferences.custom_plugin_paths);
    }

    /// Load a Standard MIDI File into the player.
    fn load_midi_file(&mut self, path: &Path) {
        match self.midi_player.load(path) {
            Ok(()) => self.set_error(format!(
                "Loaded {} ({} events)",
                self.midi_player.loaded_name().unwrap_or("file"),
                self.midi_player.event_count()
            )),
            Err(e) => self.set_error(format!("Failed to load MIDI file: {e}")),
        }
    }

    /// MIDI file (.mid) playback: load an SMF and replay it onto the live plugin.
    fn show_midi_file_player(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.label(egui::RichText::new("MIDI File Playback").strong());
            ui.horizontal(|ui| {
                if ui.button("Load MIDI File…").clicked() {
                    self.start_file_dialog(
                        DialogKind::LoadMidiFile,
                        rfd::AsyncFileDialog::new()
                            .set_title("Load MIDI File")
                            .add_filter("MIDI", &["mid", "midi"])
                            .pick_file(),
                    );
                }

                let has_file = self.midi_player.loaded_name().is_some();
                ui.add_enabled_ui(has_file && self.audio.is_some(), |ui| {
                    if self.midi_player.is_playing() {
                        if ui.button("Stop").clicked() {
                            self.midi_player.stop();
                            // Kill any notes left ringing by stopping mid-file.
                            if let Some(audio) = &self.audio {
                                audio.midi_panic();
                            }
                        }
                    } else if ui.button("Play").clicked() {
                        self.midi_player.play(Instant::now());
                    }
                });

                if let Some(name) = self.midi_player.loaded_name() {
                    ui.label(name);
                }
            });
        });
    }

    /// Parameter-automation demo: drive one parameter from a looping curve while the plugin
    /// plays (exercises the library's `ParameterAutomation` / `set_parameter` path).
    fn show_automation_demo(&mut self, ui: &mut egui::Ui) {
        // Collect (id, name) for writable parameters without holding a borrow on self.
        let params: Vec<(u32, String)> = self
            .plugin_info
            .as_ref()
            .and_then(|pi| pi.controller_info.as_ref())
            .map(|ci| {
                ci.parameters
                    .iter()
                    .map(|p| (p.id, p.title.clone()))
                    .collect()
            })
            .unwrap_or_default();

        ui.group(|ui| {
            ui.label(egui::RichText::new("Parameter Automation").strong());
            if params.is_empty() {
                ui.label("Load a plugin to automate a parameter.");
                return;
            }

            ui.horizontal(|ui| {
                let mut enabled = self.automation.enabled;
                if ui.checkbox(&mut enabled, "Enable").changed() {
                    self.automation.enabled = enabled;
                    if enabled {
                        // Default to the first parameter if none chosen; reset the time origin.
                        if self.automation.param_id.is_none() {
                            self.automation.param_id = params.first().map(|(id, _)| *id);
                        }
                        self.automation.started = Instant::now();
                    }
                }

                // Parameter picker.
                let current_name = self
                    .automation
                    .param_id
                    .and_then(|id| params.iter().find(|(pid, _)| *pid == id))
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| "(pick)".to_string());
                egui::ComboBox::from_id_salt("automation_param")
                    .selected_text(current_name)
                    .show_ui(ui, |ui| {
                        for (id, name) in &params {
                            ui.selectable_value(&mut self.automation.param_id, Some(*id), name);
                        }
                    });

                // Shape picker.
                egui::ComboBox::from_id_salt("automation_shape")
                    .selected_text(self.automation.shape.label())
                    .show_ui(ui, |ui| {
                        for s in Shape::ALL {
                            ui.selectable_value(&mut self.automation.shape, s, s.label());
                        }
                    });

                ui.add(
                    egui::DragValue::new(&mut self.automation.period_secs)
                        .speed(0.1)
                        .range(0.1..=30.0)
                        .suffix(" s"),
                );
            });

            if self.automation.enabled {
                ui.label(format!("Value: {:.3}", self.automation.last_value));
                if !self.is_processing {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        "Start processing to hear the automation.",
                    );
                }
            }
        });
    }

    fn show_midi_monitor_tab(&mut self, root_ui: &mut egui::Ui) {
        egui::CentralPanel::default().show_inside(root_ui, |ui| {
            ui.heading("MIDI Monitor");
            ui.add_space(8.0);

            // Controls
            ui.horizontal(|ui| {
                let is_paused = *self.midi_monitor_paused.lock().unwrap();
                if is_paused {
                    if ui.button("[Resume]").clicked() {
                        *self.midi_monitor_paused.lock().unwrap() = false;
                    }
                } else if ui.button("[Pause]").clicked() {
                    *self.midi_monitor_paused.lock().unwrap() = true;
                }

                if ui.button("Clear").clicked() {
                    self.midi_events.lock().unwrap().clear();
                }

                ui.separator();
                let event_count = self.midi_events.lock().unwrap().len();
                ui.label(format!("Events: {}", event_count));

                if event_count >= self.max_midi_events {
                    ui.colored_label(egui::Color32::YELLOW, "(buffer full)");
                }
            });

            ui.separator();

            // Filters
            ui.collapsing("Filters", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.midi_event_filter.show_note_events, "Note On/Off");
                    ui.checkbox(&mut self.midi_event_filter.show_cc_events, "Control Change");
                    ui.checkbox(
                        &mut self.midi_event_filter.show_program_change,
                        "Program Change",
                    );
                    ui.checkbox(&mut self.midi_event_filter.show_pitch_bend, "Pitch Bend");
                    ui.checkbox(&mut self.midi_event_filter.show_aftertouch, "Aftertouch");
                    ui.checkbox(&mut self.midi_event_filter.show_system_events, "System");
                    ui.checkbox(
                        &mut self.midi_event_filter.show_clock_events,
                        "Clock/Timing",
                    );
                    ui.checkbox(
                        &mut self.midi_event_filter.show_active_sensing,
                        "Active Sensing",
                    );
                });

                ui.horizontal(|ui| {
                    if ui.button("Show All").clicked() {
                        self.midi_event_filter = MidiEventFilter {
                            show_note_events: true,
                            show_cc_events: true,
                            show_program_change: true,
                            show_pitch_bend: true,
                            show_aftertouch: true,
                            show_system_events: true,
                            show_clock_events: true,
                            show_active_sensing: true,
                        };
                    }
                    if ui.button("Hide All").clicked() {
                        self.midi_event_filter = MidiEventFilter {
                            show_note_events: false,
                            show_cc_events: false,
                            show_program_change: false,
                            show_pitch_bend: false,
                            show_aftertouch: false,
                            show_system_events: false,
                            show_clock_events: false,
                            show_active_sensing: false,
                        };
                    }
                });
            });

            ui.separator();

            // Event list using proper table
            use egui_extras::{Column, TableBuilder};

            // Get events and calculate start time
            let events = self.midi_events.lock().unwrap().clone();
            let start_time = events
                .first()
                .map(|e| e.timestamp)
                .unwrap_or_else(Instant::now);

            // Filter events
            let filtered_events: Vec<_> = events
                .iter()
                .rev() // Show newest first
                .filter(|event| self.should_show_event(event))
                .collect();

            TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::exact(80.0)) // Time
                .column(Column::exact(50.0)) // Direction
                .column(Column::exact(100.0)) // Type
                .column(Column::exact(40.0)) // Channel
                .column(Column::exact(80.0)) // Data
                .column(Column::remainder()) // Description
                .header(20.0, |mut header| {
                    header.col(|ui| {
                        ui.strong("Time");
                    });
                    header.col(|ui| {
                        ui.strong("Dir");
                    });
                    header.col(|ui| {
                        ui.strong("Type");
                    });
                    header.col(|ui| {
                        ui.strong("Ch");
                    });
                    header.col(|ui| {
                        ui.strong("Data");
                    });
                    header.col(|ui| {
                        ui.strong("Description");
                    });
                })
                .body(|mut body| {
                    for event in filtered_events {
                        body.row(20.0, |mut row| {
                            // Time
                            row.col(|ui| {
                                let elapsed =
                                    event.timestamp.duration_since(start_time).as_secs_f64();
                                ui.monospace(format!("{:8.3}", elapsed));
                            });

                            // Direction
                            row.col(|ui| {
                                let dir_color = match event.direction {
                                    MidiDirection::Input => egui::Color32::from_rgb(100, 200, 100),
                                    MidiDirection::Output => egui::Color32::from_rgb(100, 150, 200),
                                };
                                ui.colored_label(
                                    dir_color,
                                    match event.direction {
                                        MidiDirection::Input => "In",
                                        MidiDirection::Output => "Out",
                                    },
                                );
                            });

                            // Type
                            row.col(|ui| {
                                ui.monospace(self.event_type_name(&event.event_type));
                            });

                            // Channel
                            row.col(|ui| {
                                let channel = match &event.event_type {
                                    MidiEventType::NoteOn { channel, .. }
                                    | MidiEventType::NoteOff { channel, .. }
                                    | MidiEventType::ControlChange { channel, .. }
                                    | MidiEventType::ProgramChange { channel, .. }
                                    | MidiEventType::PitchBend { channel, .. } => *channel + 1,
                                    _ => event.channel as i16 + 1,
                                };
                                ui.monospace(format!("{:2}", channel));
                            });

                            // Data
                            row.col(|ui| {
                                ui.monospace(format!("{:3} {:3}", event.data1, event.data2));
                            });

                            // Description
                            row.col(|ui| {
                                ui.label(self.format_event_description(event));
                            });
                        });
                    }
                });
        });
    }

    // Open the plugin's native editor in a standalone window (via the library's PluginWindow).
    // In-process plugins only — editors across process isolation aren't bridged yet.
    fn create_plugin_gui(&mut self) -> Result<(), String> {
        let Some(audio) = self.audio.as_ref() else {
            return Err("No plugin loaded".into());
        };
        let mut window = vst3_host::PluginWindow::new(audio.plugin());
        if let Err(e) = window.open() {
            let msg = format!("Failed to open editor: {e}");
            self.set_error(msg.clone());
            return Err(msg);
        }
        self.plugin_window = Some(window);
        self.gui_attached = true;
        Ok(())
    }

    fn close_plugin_gui(&mut self) {
        // Dropping the window closes the editor and the native window.
        self.plugin_window = None;
        self.gui_attached = false;
    }

    /// Prompt for a path and save the loaded plugin's state. Supports the library's JSON
    /// `PluginPreset` (default) and the standard `.vstpreset` interchange format, chosen by
    /// the picked file's extension. Surfaces the result through `last_error`.
    fn save_preset_dialog(&mut self) {
        if self.audio.is_none() {
            self.set_error("No plugin loaded");
            return;
        }
        self.start_file_dialog(
            DialogKind::SavePreset,
            rfd::AsyncFileDialog::new()
                .set_title("Save Plugin Preset")
                .add_filter("Plugin Preset (JSON)", &["json"])
                .add_filter("VST3 Preset", &["vstpreset"])
                .set_file_name("preset.json")
                .save_file(),
        );
    }

    /// Write the loaded plugin's state to `path`, in the format its extension asks for.
    fn save_preset_to(&mut self, path: &Path) {
        let Some(audio) = self.audio.as_ref() else {
            self.set_error("No plugin loaded");
            return;
        };

        let is_vstpreset = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vstpreset"));

        let plugin = audio.lock();
        let result = if is_vstpreset {
            plugin.save_vstpreset(path)
        } else {
            plugin.save_preset(path)
        };
        drop(plugin);

        match result {
            Ok(()) => {
                self.set_error(format!("Saved preset to {}", path.display()));
            }
            Err(e) => {
                self.set_error(format!("Failed to save preset: {e}"));
            }
        }
    }

    /// Prompt for a preset file and apply it to the loaded plugin. Accepts the library's JSON
    /// `PluginPreset` and the standard `.vstpreset` format (chosen by extension). After a
    /// successful load, re-reads parameter values so the table reflects the restored state.
    /// Surfaces the result through `last_error`.
    fn load_preset_dialog(&mut self) {
        if self.audio.is_none() {
            self.set_error("No plugin loaded");
            return;
        }
        self.start_file_dialog(
            DialogKind::LoadPreset,
            rfd::AsyncFileDialog::new()
                .set_title("Load Plugin Preset")
                .add_filter("Presets", &["json", "vstpreset"])
                .pick_file(),
        );
    }

    /// Apply the preset at `path` to the loaded plugin, in the format its extension implies.
    fn load_preset_from(&mut self, path: &Path) {
        let Some(audio) = self.audio.as_ref() else {
            self.set_error("No plugin loaded");
            return;
        };

        let is_vstpreset = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("vstpreset"));

        let result = {
            let mut plugin = audio.lock();
            if is_vstpreset {
                plugin.load_vstpreset(path)
            } else {
                plugin.load_preset(path)
            }
        };

        match result {
            Ok(()) => {
                // Re-sync the cached parameter values with the restored plugin state.
                let _ = self.refresh_parameter_values();
                self.set_error(format!("Loaded preset from {}", path.display()));
            }
            Err(e) => {
                self.set_error(format!("Failed to load preset: {e}"));
            }
        }
    }

    /// Render the loaded plugin offline to a WAV file (4 s, a held C3), preserving the current
    /// state. The live plugin is owned by the `AudioHandle` and some plugins (e.g. Dexed) can't
    /// have two instances at once, so we snapshot state, drop the live instance, render a fresh
    /// one via the library's `render_to_wav`, then reload to resume the live view.
    fn export_wav_dialog(&mut self) {
        if self.audio.is_none() {
            self.set_error("No plugin loaded");
            return;
        }
        self.start_file_dialog(
            DialogKind::ExportWav,
            rfd::AsyncFileDialog::new()
                .set_title("Export Audio to WAV")
                .add_filter("WAV audio", &["wav"])
                .set_file_name("export.wav")
                .save_file(),
        );
    }

    /// Render the loaded plugin offline to `path`, then reload it to resume the live view.
    fn export_wav_to(&mut self, path: &Path) {
        use vst3_host::midi::{MidiChannel, MidiEvent};

        let Some(plugin_path) = self.loaded_plugin_path.clone() else {
            self.set_error("No plugin loaded");
            return;
        };

        // Snapshot the live state so the export reflects the user's current tweaks.
        let state = self.audio.as_ref().and_then(|a| a.lock().save_state().ok());

        // Free the live instance before loading a fresh one for the offline render. The editor
        // window holds its own clone of the plugin `Arc`, so it has to go first — otherwise the
        // old instance survives this and single-instance plugins fail the load below.
        self.plugin_window = None;
        self.gui_attached = false;
        self.audio = None;

        let render_result = (|| -> Result<(), String> {
            let mut plugin = self
                .host
                .load_plugin(&plugin_path)
                .map_err(|e| format!("load for export: {e}"))?;
            if let Some(ref data) = state {
                let _ = plugin.load_state(data); // best-effort; render defaults if it fails
            }
            let note = MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 110,
            };
            vst3_host::simple::render_to_wav(&mut plugin, 4.0, &[note], path)
                .map_err(|e| format!("render: {e}"))
        })();

        // Resume the live view by reloading the plugin. The snapshot rides along so
        // `poll_pending_load` can restore it onto the new instance once the load completes —
        // applying it here would be too early, and would silently lose the user's tweaks.
        self.load_plugin_restoring(plugin_path, state);

        // Report the export outcome *after* starting the reload, because the reload clears the
        // status line. Not before it, either: the reload is asynchronous now, so inferring success
        // from `self.audio` here would always see `None` and always claim failure.
        match render_result {
            Ok(()) => self.set_error(format!("Exported audio to {}", path.display())),
            Err(e) => self.set_error(format!("Failed to export audio: {e}")),
        }
    }

    /// Capture the live plugin's current state into an A/B slot (for quick comparison).
    fn capture_slot(&mut self, slot: AbSlot) {
        let Some(audio) = self.audio.as_ref() else {
            self.set_error("No plugin loaded");
            return;
        };
        // Bind the result so the lock guard drops before we touch `self`.
        let result = audio.lock().save_state();
        match result {
            Ok(data) => {
                match slot {
                    AbSlot::A => self.slot_a = Some(data),
                    AbSlot::B => self.slot_b = Some(data),
                }
                self.set_error(format!("Captured state into slot {}", ab_slot_label(slot)));
            }
            Err(e) => self.set_error(format!(
                "Failed to capture slot {}: {e}",
                ab_slot_label(slot)
            )),
        }
    }

    /// Apply a previously-captured A/B slot to the live plugin and re-sync the parameter table.
    fn apply_slot(&mut self, slot: AbSlot) {
        let data = match slot {
            AbSlot::A => self.slot_a.clone(),
            AbSlot::B => self.slot_b.clone(),
        };
        let Some(data) = data else {
            self.set_error(format!("Slot {} is empty", ab_slot_label(slot)));
            return;
        };
        let Some(audio) = self.audio.as_ref() else {
            self.set_error("No plugin loaded");
            return;
        };
        let result = audio.lock().load_state(&data);
        match result {
            Ok(()) => {
                self.active_slot = Some(slot);
                let _ = self.refresh_parameter_values();
                self.set_error(format!("Applied slot {}", ab_slot_label(slot)));
            }
            Err(e) => self.set_error(format!("Failed to apply slot {}: {e}", ab_slot_label(slot))),
        }
    }

    fn set_parameter_value(&mut self, param_id: u32, normalized_value: f64) -> Result<(), String> {
        let audio = match &self.audio {
            Some(a) => a,
            None => return Err("No plugin loaded".to_string()),
        };

        // Lock-free: queue the change onto the control ring; the audio callback applies it on
        // the next block. Validate the range here since the ring push can't report it back.
        if !(0.0..=1.0).contains(&normalized_value) {
            return Err(format!(
                "Parameter value {normalized_value} out of range 0.0..=1.0"
            ));
        }
        audio.set_parameter(param_id, normalized_value);

        // The live state now diverges from any applied A/B snapshot — drop the stale indicator.
        self.active_slot = None;

        // Update our cached parameter info for display.
        if let Some(ref mut plugin_info) = self.plugin_info {
            if let Some(ref mut controller_info) = plugin_info.controller_info {
                if let Some(param) = controller_info
                    .parameters
                    .iter_mut()
                    .find(|p| p.id == param_id)
                {
                    param.current_value = normalized_value;
                }
            }
        }
        Ok(())
    }

    fn refresh_parameter_values(&mut self) -> Result<(), String> {
        let audio = match &self.audio {
            Some(a) => a,
            None => return Err("No plugin loaded".to_string()),
        };

        let plugin = audio.lock();
        if let Some(ref mut plugin_info) = self.plugin_info {
            if let Some(ref mut controller_info) = plugin_info.controller_info {
                for param in &mut controller_info.parameters {
                    if let Ok(v) = plugin.get_parameter(param.id) {
                        param.current_value = v;
                    }
                }
            }
        }
        Ok(())
    }

    fn get_filtered_parameters<'a>(
        &self,
        parameters: &'a [ParameterInfo],
    ) -> Vec<(usize, &'a ParameterInfo)> {
        parameters
            .iter()
            .enumerate()
            .filter(|(_, param)| {
                // Search filter
                if !self.parameter_search.is_empty() {
                    let search_lower = self.parameter_search.to_lowercase();
                    let title_match = param.title.to_lowercase().contains(&search_lower);
                    let id_match = param.id.to_string().contains(&search_lower);
                    let units_match = param.units.to_lowercase().contains(&search_lower);

                    if !(title_match || id_match || units_match) {
                        return false;
                    }
                }

                // Type filter
                let type_matches = match self.parameter_filter {
                    ParameterFilter::All => true,
                    ParameterFilter::Writable => (param.flags & 0x1) == 0, // Not read-only
                    ParameterFilter::ReadOnly => (param.flags & 0x1) != 0, // Read-only
                    ParameterFilter::HasSteps => param.step_count > 0,
                    ParameterFilter::HasUnits => !param.units.is_empty(),
                };

                // Modified filter
                let modified_matches = !self.show_only_modified
                    || (param.current_value - param.default_normalized_value).abs() > 0.001;

                type_matches && modified_matches
            })
            .collect()
    }

    /// Load a plugin through the `vst3-host` library and start playing it.
    ///
    /// The loaded `Plugin` lives inside `self.audio` (an `AudioHandle`) for its whole
    /// lifetime; all parameter / MIDI / processing access goes through `self.audio.lock()`.
    ///
    /// Introspection runs on a background thread (it can be slow), then `update` polls
    /// [`Self::poll_pending_load`], which performs the actual load on the UI thread — required, see
    /// [`Self::load_on_ui_thread`]. `restore_state` is applied to the freshly loaded plugin, for
    /// callers that are reloading a live instance and need to put its state back.
    fn load_plugin(&mut self, plugin_path: String) {
        self.load_plugin_restoring(plugin_path, None)
    }

    fn load_plugin_restoring(&mut self, plugin_path: String, restore_state: Option<Vec<u8>>) {
        println!("Loading plugin: {}", plugin_path);

        // Drop any previously playing plugin first (stops audio, releases the device).
        self.audio = None;
        self.loaded_plugin_path = None;
        self.plugin_info = None;
        self.selected_parameter = None;
        self.current_page = 0;
        self.plugin_window = None; // close any open editor from the previous plugin
        self.gui_attached = false;
        self.is_processing = false;
        self.report_json = None;
        self.last_error = None;
        self.last_error_time = None;
        // Parameter ids are per-plugin: an enabled LFO would otherwise keep writing the previous
        // plugin's id into the new one, and the "being edited" highlight would stick to a
        // parameter that no longer exists.
        self.automation.detach();
        self.parameter_being_edited = None;
        // Keys held on the virtual keyboard belong to the instance that is going away; their
        // note-offs can never reach it.
        self.pressed_keys.clear();
        // A/B snapshots belong to the previous plugin; applying them to a different plugin would
        // feed it a foreign state blob. Clear them on every load.
        self.slot_a = None;
        self.slot_b = None;
        self.active_slot = None;
        self.plugin_path = plugin_path.clone();

        let name = get_plugin_name_from_path(&plugin_path);
        let path = plugin_path;
        let scan_path = path.clone(); // moved into the worker thread
        let (tx, rx) = std::sync::mpsc::channel();

        // Introspection only. `load_plugin`/`play` happen on the UI thread in
        // `poll_pending_load` — see `PendingLoad`.
        std::thread::spawn(move || {
            let result = vst3_host::get_detailed_plugin_info(std::path::Path::new(&scan_path))
                .map_err(|e| format!("Failed to introspect plugin: {e}"));
            let _ = tx.send(result);
        });

        self.pending_load = Some(PendingLoad {
            name,
            path,
            restore_state,
            rx,
        });
    }

    /// Poll the in-flight background load (if any) and finalize it when ready.
    fn poll_pending_load(&mut self) {
        let Some(pending) = &self.pending_load else {
            return;
        };
        match pending.rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => {} // still loading
            Ok(Ok(detail)) => {
                // Take the pending entry before loading: `load_on_ui_thread` can fail, and either
                // way this load is finished.
                let pending = self.pending_load.take().expect("checked above");
                match self.load_on_ui_thread(&pending.path, pending.restore_state.as_deref()) {
                    Ok(params) => {
                        // Only now is this plugin the current one: the list marks it as such and
                        // stops offering to load it.
                        self.loaded_plugin_path = Some(pending.path.clone());
                        self.report_json =
                            vst3_host::PluginReport::new(detail.clone(), params.clone())
                                .to_json()
                                .ok();
                        self.plugin_info = Some(Self::build_plugin_info(&detail, &params));
                        println!("Plugin loaded successfully!");
                        if self.preferences.auto_start_processing {
                            if let Err(e) = self.start_processing() {
                                self.set_error(format!("Failed to auto-start processing: {e}"));
                            }
                        }
                    }
                    Err(e) => self.set_error(e),
                }
            }
            Ok(Err(e)) => {
                self.set_error(e);
                self.pending_load = None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.set_error("Plugin load thread stopped unexpectedly");
                self.pending_load = None;
            }
        }
    }

    /// Build the host, load the plugin and start audio — on the UI thread, deliberately.
    ///
    /// `docs/explanation/threading.md` requires `load_plugin` to run on the thread that will drive
    /// the GUI: a plugin that creates its controller's resources on the calling thread crashes when
    /// its editor is later opened from another one. That costs a brief UI stall while the plugin
    /// initialises, which is the right trade against a crash on "Open GUI".
    fn load_on_ui_thread(
        &mut self,
        path: &str,
        restore_state: Option<&[u8]>,
    ) -> Result<Vec<vst3_host::parameters::Parameter>, String> {
        let mut host = Vst3Host::builder()
            .sample_rate(self.sample_rate)
            .block_size(self.block_size as usize)
            .build()
            .map_err(|e| format!("Failed to build host: {e}"))?;
        let mut plugin = host
            .load_plugin(path)
            .map_err(|e| format!("Failed to load plugin: {e}"))?;
        if let Some(state) = restore_state {
            // Best-effort: a plugin that rejects the blob still loads, just at its defaults.
            let _ = plugin.load_state(state);
        }
        let params = plugin.get_parameters().unwrap_or_default();
        let audio = host
            .play(plugin)
            .map_err(|e| format!("Failed to start audio playback: {e}"))?;
        self.is_processing = audio.lock().is_processing();
        self.audio = Some(audio);
        self.host = host;
        Ok(params)
    }

    /// Map the library's `DetailedPluginInfo` + parameter list into the inspector's own
    /// `PluginInfo` (which drives the existing UI rendering).
    fn build_plugin_info(
        detail: &vst3_host::DetailedPluginInfo,
        params: &[vst3_host::parameters::Parameter],
    ) -> PluginInfo {
        let map_buses = |buses: &[vst3_host::BusInfo]| -> Vec<BusInfo> {
            buses
                .iter()
                .map(|b| BusInfo {
                    name: b.name.clone(),
                    bus_type: b.bus_type,
                    flags: b.flags,
                    channel_count: b.channel_count,
                })
                .collect()
        };

        let component_info = ComponentInfo {
            bus_count_inputs: detail.buses.audio_inputs.len() as i32,
            bus_count_outputs: detail.buses.audio_outputs.len() as i32,
            audio_inputs: map_buses(&detail.buses.audio_inputs),
            audio_outputs: map_buses(&detail.buses.audio_outputs),
            event_inputs: map_buses(&detail.buses.event_inputs),
            event_outputs: map_buses(&detail.buses.event_outputs),
            supports_processing: true,
        };

        let parameters: Vec<ParameterInfo> = params
            .iter()
            .map(|p| ParameterInfo {
                id: p.id,
                title: p.name.clone(),
                short_title: String::new(),
                units: p.unit.clone(),
                step_count: p.step_count,
                default_normalized_value: p.default,
                unit_id: 0,
                flags: p.flags as i32,
                current_value: p.value,
            })
            .collect();

        PluginInfo {
            summary: detail.info.clone(),
            factory_info: FactoryInfo {
                vendor: detail.factory.vendor.clone(),
                url: detail.factory.url.clone(),
                email: detail.factory.email.clone(),
                flags: detail.factory.flags,
            },
            classes: detail
                .classes
                .iter()
                .map(|c| ClassInfo {
                    name: c.name.clone(),
                    category: c.category.clone(),
                    class_id: c.class_id.clone(),
                    cardinality: c.cardinality,
                    version: c.version.clone(),
                })
                .collect(),
            component_info: Some(component_info),
            controller_info: Some(ControllerInfo {
                parameter_count: parameters.len() as i32,
                parameters,
            }),
            has_gui: detail.info.has_gui,
            gui_size: None,
        }
    }

    fn stop_processing(&mut self) {
        if let Some(audio) = &self.audio {
            if let Err(e) = audio.lock().stop_processing() {
                println!("stop_processing failed: {e}");
            }
        }
        self.is_processing = false;
    }

    fn start_processing(&mut self) -> Result<(), String> {
        let audio = match &self.audio {
            Some(a) => a,
            None => return Err("No plugin loaded".to_string()),
        };
        audio
            .lock()
            .start_processing()
            .map_err(|e| format!("Failed to start processing: {e}"))?;
        self.is_processing = true;
        Ok(())
    }

    fn current_midi_channel(&self) -> MidiChannel {
        MidiChannel::from_index(self.selected_midi_channel as u8).unwrap_or(MidiChannel::Ch1)
    }

    /// Send a MIDI Note On event to the plugin (velocity 0.0..=1.0).
    fn send_midi_note_on(&mut self, channel: i16, pitch: i16, velocity: f32) -> Result<(), String> {
        // Log to the MIDI monitor (events the app sends).
        self.log_midi_event(
            MidiDirection::Input,
            0, // Note On
            channel as u8,
            pitch as u8,
            (velocity * 127.0) as u8,
        );

        let ch = self.current_midi_channel();
        let audio = match &self.audio {
            Some(a) => a,
            None => return Err("No plugin loaded".to_string()),
        };
        // Lock-free: queue onto the control ring (applied on the next audio block).
        audio.send_midi(vst3_host::midi::MidiEvent::NoteOn {
            channel: ch,
            note: pitch as u8,
            velocity: (velocity * 127.0) as u8,
        });
        Ok(())
    }

    /// Send a MIDI Note Off event.
    fn send_midi_note_off(
        &mut self,
        channel: i16,
        pitch: i16,
        velocity: f32,
    ) -> Result<(), String> {
        self.log_midi_event(
            MidiDirection::Input,
            1, // Note Off
            channel as u8,
            pitch as u8,
            (velocity * 127.0) as u8,
        );

        let ch = self.current_midi_channel();
        let audio = match &self.audio {
            Some(a) => a,
            None => return Err("No plugin loaded".to_string()),
        };
        audio.send_midi(vst3_host::midi::MidiEvent::NoteOff {
            channel: ch,
            note: pitch as u8,
            velocity: (velocity * 127.0) as u8,
        });
        Ok(())
    }

    // MIDI Panic — uses the library's dedicated all-notes-off / all-sounds-off.
    fn send_midi_panic(&mut self) {
        println!("Sending MIDI Panic...");
        if let Some(audio) = &self.audio {
            audio.midi_panic();
            println!("MIDI Panic queued");
        } else {
            println!("Cannot send MIDI Panic: no plugin loaded");
        }
    }

    // Audio Panic — stop processing and clear the VU meters.
    fn audio_panic(&mut self) {
        println!("Audio Panic - stopping processing");
        if let Some(audio) = &self.audio {
            let mut p = audio.lock();
            let _ = p.midi_panic();
            let _ = p.stop_processing();
        }
        self.is_processing = false;

        if let Ok(mut m) = self.meter_left.lock() {
            m.reset();
        }
        if let Ok(mut m) = self.meter_right.lock() {
            m.reset();
        }
        println!("Audio panic complete");
    }

    fn should_show_event(&self, event: &MidiEvent) -> bool {
        match &event.event_type {
            MidiEventType::NoteOn { .. } | MidiEventType::NoteOff { .. } => {
                self.midi_event_filter.show_note_events
            }
            MidiEventType::ControlChange { .. } => self.midi_event_filter.show_cc_events,
            MidiEventType::ProgramChange { .. } => self.midi_event_filter.show_program_change,
            MidiEventType::PitchBend { .. } => self.midi_event_filter.show_pitch_bend,
            MidiEventType::Aftertouch | MidiEventType::ChannelPressure => {
                self.midi_event_filter.show_aftertouch
            }
            MidiEventType::SystemExclusive | MidiEventType::Reset => {
                self.midi_event_filter.show_system_events
            }
            MidiEventType::Clock
            | MidiEventType::Start
            | MidiEventType::Continue
            | MidiEventType::Stop => self.midi_event_filter.show_clock_events,
            MidiEventType::ActiveSensing => self.midi_event_filter.show_active_sensing,
            MidiEventType::Other { .. } => true,
        }
    }

    fn event_type_name(&self, event_type: &MidiEventType) -> &'static str {
        match event_type {
            MidiEventType::NoteOn { .. } => "Note On",
            MidiEventType::NoteOff { .. } => "Note Off",
            MidiEventType::ControlChange { .. } => "CC",
            MidiEventType::ProgramChange { .. } => "Prog Change",
            MidiEventType::PitchBend { .. } => "Pitch Bend",
            MidiEventType::Aftertouch => "Aftertouch",
            MidiEventType::ChannelPressure => "Ch Pressure",
            MidiEventType::SystemExclusive => "SysEx",
            MidiEventType::Clock => "Clock",
            MidiEventType::Start => "Start",
            MidiEventType::Continue => "Continue",
            MidiEventType::Stop => "Stop",
            MidiEventType::ActiveSensing => "Active Sense",
            MidiEventType::Reset => "Reset",
            MidiEventType::Other { .. } => "Other",
        }
    }

    fn format_event_description(&self, event: &MidiEvent) -> String {
        match &event.event_type {
            MidiEventType::NoteOn {
                pitch, velocity, ..
            } => {
                let note_name = self.note_number_to_name(*pitch as u8);
                format!("{} velocity {}", note_name, (*velocity * 127.0) as u8)
            }
            MidiEventType::NoteOff {
                pitch, velocity, ..
            } => {
                let note_name = self.note_number_to_name(*pitch as u8);
                format!("{} velocity {}", note_name, (*velocity * 127.0) as u8)
            }
            MidiEventType::ControlChange {
                controller, value, ..
            } => {
                format!("CC {} = {}", controller, value)
            }
            MidiEventType::ProgramChange { program, .. } => {
                format!("Program {}", program)
            }
            MidiEventType::PitchBend { value, .. } => {
                format!("Value: {} ({})", value, value - 8192)
            }
            MidiEventType::Aftertouch => {
                format!("Key {} pressure {}", event.data1, event.data2)
            }
            MidiEventType::ChannelPressure => {
                format!("Pressure {}", event.data1)
            }
            _ => String::new(),
        }
    }

    fn note_number_to_name(&self, note: u8) -> String {
        midi_note_to_name(note)
    }

    fn log_midi_event(
        &self,
        direction: MidiDirection,
        event_type: u16,
        channel: u8,
        data1: u8,
        data2: u8,
    ) {
        if let Ok(is_paused) = self.midi_monitor_paused.lock() {
            if *is_paused {
                return;
            }
        }

        let midi_type = match event_type as u32 {
            0 => match data2 {
                0 => MidiEventType::NoteOff {
                    pitch: data1 as i16,
                    velocity: 0.0,
                    channel: channel as i16,
                },
                _ => MidiEventType::NoteOn {
                    pitch: data1 as i16,
                    velocity: data2 as f32 / 127.0,
                    channel: channel as i16,
                },
            },
            1 => MidiEventType::NoteOff {
                pitch: data1 as i16,
                velocity: data2 as f32 / 127.0,
                channel: channel as i16,
            },
            2 => MidiEventType::Aftertouch,
            3 => MidiEventType::ControlChange {
                controller: data1,
                value: data2,
                channel: channel as i16,
            },
            4 => MidiEventType::ProgramChange {
                program: data1,
                channel: channel as i16,
            },
            5 => MidiEventType::ChannelPressure,
            6 => MidiEventType::PitchBend {
                value: ((data2 as i16) << 7) | (data1 as i16),
                channel: channel as i16,
            },
            _ => MidiEventType::Other {
                status: event_type as u8,
                data1,
                data2,
            },
        };

        let event = MidiEvent {
            timestamp: Instant::now(),
            direction,
            event_type: midi_type,
            channel,
            data1,
            data2,
        };

        if let Ok(mut events) = self.midi_events.lock() {
            // Keep buffer size under control
            if events.len() >= self.max_midi_events {
                events.remove(0);
            }
            events.push(event);
        }
    }

    fn draw_piano_keyboard(&mut self, ui: &mut egui::Ui) {
        let white_key_width = 24.0;
        let white_key_height = 120.0;
        let black_key_width = 16.0;
        let black_key_height = 80.0;

        // Define notes for 6 octaves (C0 to C6)
        let octave_start = 0;
        let octave_count = 6;

        // Calculate total width needed
        let keys_per_octave = 7;
        let total_white_keys = keys_per_octave * octave_count + 1; // +1 for final C
        let total_width = total_white_keys as f32 * white_key_width;

        // Allocate space for the keyboard
        let (response, painter) = ui.allocate_painter(
            egui::vec2(total_width, white_key_height),
            egui::Sense::click_and_drag(),
        );

        let rect = response.rect;
        let mouse_pos = response.interact_pointer_pos();

        // Track which key is being interacted with
        let mut key_under_mouse: Option<i16> = None;

        // Helper to calculate note number
        let note_for_white_key = |octave: i32, key_in_octave: i32| -> i16 {
            let _white_key_offsets = [0, 2, 4, 5, 7, 9, 11]; // C, D, E, F, G, A, B
            let note_names = ["C", "D", "E", "F", "G", "A", "B"];

            // Generate the note name (e.g., "C3")
            let note_name = format!("{}{}", note_names[key_in_octave as usize], octave);

            // Convert to MIDI note using our helper
            note_name_to_midi(&note_name).unwrap_or(0) as i16
        };

        // Draw white keys first
        for octave in 0..=octave_count {
            let keys_in_octave = if octave == octave_count {
                1
            } else {
                keys_per_octave
            };

            for key in 0..keys_in_octave {
                let x = rect.left() + (octave * keys_per_octave + key) as f32 * white_key_width;
                let key_rect = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    egui::vec2(white_key_width - 1.0, white_key_height),
                );

                let note = note_for_white_key(octave_start + octave, key);
                let is_pressed = self.pressed_keys.contains(&note);

                // Check if mouse is over this key
                let mut is_hover = false;
                if let Some(pos) = mouse_pos {
                    if key_rect.contains(pos) && key_under_mouse.is_none() {
                        key_under_mouse = Some(note);
                        is_hover = true;
                    }
                }

                // Draw the key
                let color = if is_pressed {
                    egui::Color32::GRAY
                } else if is_hover {
                    egui::Color32::from_gray(240)
                } else {
                    egui::Color32::WHITE
                };

                painter.rect_filled(key_rect, egui::CornerRadius::ZERO, color);
                painter.rect_stroke(
                    key_rect,
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(1.0_f32, egui::Color32::BLACK),
                    egui::epaint::StrokeKind::Middle,
                );

                // Draw note label
                let note_names = ["C", "D", "E", "F", "G", "A", "B"];
                let label = format!("{}{}", note_names[key as usize], octave_start + octave);
                painter.text(
                    egui::pos2(x + white_key_width / 2.0, rect.bottom() - 20.0),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::default(),
                    egui::Color32::BLACK,
                );

                // Draw MIDI number
                let midi_num = format!("{}", note);
                painter.text(
                    egui::pos2(x + white_key_width / 2.0, rect.bottom() - 8.0),
                    egui::Align2::CENTER_CENTER,
                    midi_num,
                    egui::FontId::new(10.0, egui::FontFamily::Proportional),
                    egui::Color32::from_gray(100),
                );
            }
        }

        // Draw black keys
        for octave in 0..octave_count {
            // Black keys positions within an octave (after C, D, F, G, A)
            let black_key_positions = [(0, 1), (1, 3), (3, 6), (4, 8), (5, 10)]; // (white_key_index, semitone_offset)

            for (i, (white_idx, _semitone)) in black_key_positions.iter().enumerate() {
                let x = rect.left()
                    + (octave * keys_per_octave + white_idx) as f32 * white_key_width
                    + white_key_width
                    - black_key_width / 2.0;

                let key_rect = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    egui::vec2(black_key_width, black_key_height),
                );

                // Use our helper to convert the note name to MIDI
                let black_note_names = ["C#", "D#", "F#", "G#", "A#"];
                let note_name = format!("{}{}", black_note_names[i], octave_start + octave);
                let note = note_name_to_midi(&note_name).unwrap_or(0) as i16;
                let is_pressed = self.pressed_keys.contains(&note);

                // Check if mouse is over this key (black keys take priority)
                let mut is_hover = false;
                if let Some(pos) = mouse_pos {
                    if key_rect.contains(pos) {
                        key_under_mouse = Some(note);
                        is_hover = true;
                    }
                }

                // Draw the key
                let color = if is_pressed {
                    egui::Color32::from_gray(60)
                } else if is_hover {
                    egui::Color32::from_gray(40)
                } else {
                    egui::Color32::BLACK
                };

                painter.rect_filled(key_rect, egui::CornerRadius::ZERO, color);
                painter.rect_stroke(
                    key_rect,
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(1.0_f32, egui::Color32::DARK_GRAY),
                    egui::epaint::StrokeKind::Middle,
                );

                // Draw MIDI number on black key
                let text_color = if is_pressed {
                    egui::Color32::from_gray(200)
                } else {
                    egui::Color32::from_gray(150)
                };
                let midi_num = format!("{}", note);
                painter.text(
                    egui::pos2(x + black_key_width / 2.0, key_rect.bottom() - 8.0),
                    egui::Align2::CENTER_CENTER,
                    midi_num,
                    egui::FontId::new(9.0, egui::FontFamily::Proportional),
                    text_color,
                );
            }
        }

        // Handle mouse interactions
        if let Some(note) = key_under_mouse {
            if response.drag_started()
                || (response.is_pointer_button_down_on() && !self.pressed_keys.contains(&note))
            {
                // Mouse down - send note on
                if !self.pressed_keys.contains(&note) {
                    self.pressed_keys.insert(note);
                    if let Err(e) = self.send_midi_note_on(self.selected_midi_channel, note, 0.8) {
                        self.set_error(format!("Failed to send note on: {e}"));
                    }
                }
            }
        }

        // Check for released keys
        if response.drag_stopped() || !response.is_pointer_button_down_on() {
            // Mouse up - send note off for all pressed keys
            for &note in self.pressed_keys.clone().iter() {
                if let Err(e) = self.send_midi_note_off(self.selected_midi_channel, note, 0.0) {
                    self.set_error(format!("Failed to send note off: {e}"));
                }
            }
            self.pressed_keys.clear();
        }
    }
}

impl VST3Inspector {
    fn from_path(path: &str) -> Self {
        let sample_rate = 48000.0;
        let block_size = 512;

        // Restore persisted session state (tab, MIDI channel) from preferences.
        let preferences = Preferences::load();
        let current_tab = preferences.last_tab.clone().unwrap_or(Tab::Plugins);
        let selected_midi_channel = preferences.last_midi_channel.unwrap_or(0).clamp(0, 15);

        // Build the library host once. If this fails we still construct a usable (but
        // plugin-less) inspector so the GUI can launch and surface the error.
        let host = Vst3Host::builder()
            .sample_rate(sample_rate)
            .block_size(block_size as usize)
            .build()
            .unwrap_or_else(|e| {
                eprintln!("Failed to build Vst3Host: {e}");
                // Fall back to a default host; if that also fails, panic is acceptable
                // since the app cannot function without it.
                Vst3Host::new().expect("failed to build a default Vst3Host")
            });

        Self {
            plugin_path: path.to_string(),
            loaded_plugin_path: None,
            plugin_info: None,
            report_json: None,
            plugin_window: None,
            discovered_plugins: Vec::new(),
            host,
            audio: None,
            pending_load: None,
            last_error: None,
            last_error_time: None,
            gui_attached: false,
            selected_parameter: None,
            parameter_search: String::new(),
            parameter_filter: ParameterFilter::All,
            show_only_modified: false,
            table_scroll_to_selected: false,
            current_page: 0,
            items_per_page: 50,
            current_tab,
            parameter_being_edited: None,
            is_processing: false,
            block_size,
            sample_rate,
            pressed_keys: HashSet::new(),
            selected_midi_channel,
            midi_events: Arc::new(Mutex::new(Vec::new())),
            midi_event_filter: MidiEventFilter::default(),
            midi_monitor_paused: Arc::new(Mutex::new(false)),
            max_midi_events: 1000,
            preferences,
            // 20 dB/s fall, 3 s peak-hold — the classic VU-meter ballistic.
            meter_left: Arc::new(Mutex::new(PeakMeter::new(20.0, Duration::from_secs(3)))),
            meter_right: Arc::new(Mutex::new(PeakMeter::new(20.0, Duration::from_secs(3)))),
            slot_a: None,
            slot_b: None,
            active_slot: None,
            automation: AutomationState::new(),
            midi_player: MidiFilePlayer::default(),
            midi_input: MidiInputState::default(),
            midi_input_ports: MidiInputState::list_ports(),
            pending_dialog: None,
        }
    }
}

/// What the plugin list should offer for one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginRowState {
    /// Loaded and playing right now.
    Loaded,
    /// Its load is in flight.
    Loading,
    /// Not loaded — offer to load it.
    Available,
}

/// Classify a discovered plugin against the loaded one and the one currently being loaded.
///
/// A load that is merely requested is neither: reporting an in-flight (or failed) load as the
/// current plugin hides the row's Load button, leaving no way to retry it.
fn plugin_row_state(path: &str, loaded: Option<&str>, loading: Option<&str>) -> PluginRowState {
    if loading == Some(path) {
        PluginRowState::Loading
    } else if loaded == Some(path) {
        PluginRowState::Loaded
    } else {
        PluginRowState::Available
    }
}

/// Clamp a page index to the last page that still holds rows, so a filter (or a Reset that drops
/// a parameter out of the "modified" set) shrinking the list can't strand the view past the end.
fn clamp_page(page: usize, item_count: usize, items_per_page: usize) -> usize {
    let total_pages = item_count.div_ceil(items_per_page.max(1)).max(1);
    page.min(total_pages - 1)
}

fn get_plugin_name_from_path(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ab_slot_label_maps() {
        assert_eq!(ab_slot_label(AbSlot::A), "A");
        assert_eq!(ab_slot_label(AbSlot::B), "B");
    }

    #[test]
    fn a_plugin_is_only_current_once_its_load_succeeded() {
        let path = "/plugins/Dexed.vst3";
        // Nothing loaded yet: the row must offer to load it.
        assert_eq!(
            plugin_row_state(path, None, None),
            PluginRowState::Available
        );
        // Requested but not finished — and a load that then fails leaves no loaded path, so the
        // row goes back to offering "Load" rather than claiming to be current forever.
        assert_eq!(
            plugin_row_state(path, None, Some(path)),
            PluginRowState::Loading
        );
        assert_eq!(
            plugin_row_state(path, Some("/plugins/Other.vst3"), None),
            PluginRowState::Available
        );
        assert_eq!(
            plugin_row_state(path, Some(path), None),
            PluginRowState::Loaded
        );
        // Reloading the current plugin reports the in-flight state, not "Current".
        assert_eq!(
            plugin_row_state(path, Some(path), Some(path)),
            PluginRowState::Loading
        );
    }

    #[test]
    fn page_is_clamped_to_the_last_page_with_rows() {
        // 25 items at 25 per page is one page: any page index collapses to 0.
        assert_eq!(clamp_page(0, 25, 25), 0);
        assert_eq!(clamp_page(1, 25, 25), 0);
        assert_eq!(clamp_page(9, 25, 25), 0);
        // 26 items is two pages.
        assert_eq!(clamp_page(1, 26, 25), 1);
        assert_eq!(clamp_page(2, 26, 25), 1);
        // An empty list still has a (single) page 0.
        assert_eq!(clamp_page(3, 0, 25), 0);
        // A pathological page size must not divide by zero (it degrades to one item per page).
        assert_eq!(clamp_page(3, 10, 0), 3);
        assert_eq!(clamp_page(30, 10, 0), 9);
    }

    #[test]
    fn test_midi_conversions() {
        // Test some known values using C3=60 convention
        assert_eq!(note_name_to_midi("C3"), Some(60)); // User's desired C3
        assert_eq!(note_name_to_midi("C2"), Some(48));
        assert_eq!(note_name_to_midi("A3"), Some(69)); // Concert A
        assert_eq!(note_name_to_midi("C-2"), Some(0));
        assert_eq!(note_name_to_midi("G8"), Some(127));

        // Test reverse conversion
        assert_eq!(midi_note_to_name(60), "C3");
        assert_eq!(midi_note_to_name(48), "C2");
        assert_eq!(midi_note_to_name(69), "A3");
        assert_eq!(midi_note_to_name(0), "C-2");
        assert_eq!(midi_note_to_name(127), "G8");

        // Test accidentals
        assert_eq!(note_name_to_midi("C#3"), Some(61));
        assert_eq!(note_name_to_midi("Db3"), Some(61));
        assert_eq!(note_name_to_midi("F#3"), Some(66));

        // Print for debugging
        println!("C3 = MIDI {}", note_name_to_midi("C3").unwrap());
        println!("C4 = MIDI {}", note_name_to_midi("C4").unwrap());
        println!("C5 = MIDI {}", note_name_to_midi("C5").unwrap());
    }
}
