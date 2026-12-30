# vst3-host

[![Crates.io](https://img.shields.io/crates/v/vst3-host.svg)](https://crates.io/crates/vst3-host)
[![Docs.rs](https://docs.rs/vst3-host/badge.svg)](https://docs.rs/vst3-host)
[![CI](https://github.com/HelgeSverre/rust-vst3-host/actions/workflows/ci.yml/badge.svg)](https://github.com/HelgeSverre/rust-vst3-host/actions/workflows/ci.yml)
[![License](https://img.shields.io/crates/l/vst3-host.svg)](#license)

Host VST3 plugins from safe Rust. Discover installed plugins, load them, play audio through
them, drive their parameters and MIDI, render offline to a WAV file, open their editors, and
run them in a child process so a plugin crash cannot take your application down.

The public API contains no `unsafe` and exposes no COM pointers. All VST3 COM interaction
lives inside the crate.

Dropping a plugin terminates its component and controller. On Linux/Android and with the
standard macOS CFBundle loader, the initialized module, one factory reference, and its host
context remain resident until process exit so JUCE plugins can be loaded again safely.
Memory and module resources for each distinct loaded binary remain allocated for that process.
Call `vst3_host::unload_idle_modules()` at shutdown to release them and run each module's
exit function, or use process isolation to reclaim them by exiting the helper.

```rust
use vst3_host::{midi::MidiChannel, simple};

fn main() -> vst3_host::Result<()> {
    // Load a synth and start it playing through the default audio device.
    let plugin = simple::load_plugin("/Library/Audio/Plug-Ins/VST3/Dexed.vst3")?;
    let audio = simple::play(plugin)?;

    // Play middle C (MIDI note 60) for one second.
    audio.lock().send_midi_note(60, 100, MidiChannel::Ch1)?;
    std::thread::sleep(std::time::Duration::from_secs(1));
    audio.lock().send_midi_note_off(60, MidiChannel::Ch1)?;
    Ok(())
}
```

## Install

```toml
[dependencies]
vst3-host = "0.13"
```

No VST3 SDK is needed: the `vst3` dependency ships pre-generated bindings. `libclang` must be
installed because `cpal` builds its audio bindings with bindgen on macOS and Linux. The
minimum supported Rust version is 1.85.

## Usage

Each section below shows the smallest working form. The linked guide covers the options.

### Find plugins

```rust
use vst3_host::Vst3Host;

let mut host = Vst3Host::builder()
    .scan_default_paths()              // the standard VST3 folders for your OS
    .add_scan_path("/my/plugins")      // plus your own
    .build()?;

for info in host.discover_plugins()? {
    println!("{} by {} ({} out)", info.name, info.vendor, info.audio_outputs);
}
```

`discover_plugins` instantiates every plugin in your process. Use `discover_plugins_safe` to
introspect each one in a throwaway child process: a plugin that crashes or hangs during
loading is reported in `report.skipped` instead of ending your scan.

```rust
let report = host.discover_plugins_safe();
for detailed in &report.plugins {
    println!("{} by {}", detailed.info.name, detailed.factory.vendor);
}
for skip in &report.skipped {
    eprintln!("skipped {}", skip.path().display());
}
```

To list what a file contains without instantiating anything (names, class ids, and whether
each class is an instrument or an effect), call `vst3_host::list_plugin_classes(path)`.
Guide: [Discover installed plugins](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/discover-plugins.md).

### Read and set parameters

Parameter values are normalized to `0.0..=1.0`. `format_parameter` renders a value the way the
plugin's own UI shows it, `parse_parameter` parses display text back to a normalized value, and
`Parameter::is_list` identifies discrete list parameters (`kIsList`).

```rust
use vst3_host::simple;

let mut plugin = simple::load_plugin("/Library/Audio/Plug-Ins/VST3/Dexed.vst3")?;

for p in plugin.get_parameters()?.iter().take(5) {
    println!("{:>5}  {}  {:.3}", p.id, p.name, p.value);
}

// Look up by the name the plugin declares, then set and display it.
let cutoff = plugin.find_parameter("Cutoff")?;
plugin.set_parameter(cutoff.id, 0.5)?;
let shown = plugin.format_parameter(cutoff.id, plugin.get_parameter(cutoff.id)?)?;
println!("{} = {shown}", cutoff.name);   // the plugin's own display text
```

Parameter names and ids differ between plugins. Guide: [Control parameters](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/control-parameters.md).

### Send MIDI

MIDI note numbers follow the convention C3 = 60 (`midi::note_to_name(60) == "C3"`).

```rust
use vst3_host::midi::{cc, MidiChannel, MidiEvent};
use vst3_host::NoteExpressionType;

plugin.send_midi_cc(cc::MODULATION, 64, MidiChannel::Ch1)?;
plugin.send_midi_event(MidiEvent::PitchBend { channel: MidiChannel::Ch1, value: 10000 })?;

// Start the note 256 frames into the next audio block.
let note = MidiEvent::NoteOn { channel: MidiChannel::Ch1, note: 60, velocity: 110 };
plugin.send_midi_event_at(note, 256)?;

// Per-note expression (MPE-style): note_on returns a handle for that one note.
let id = plugin.note_on(MidiChannel::Ch1, 60, 100)?;
plugin.send_note_expression(id, NoteExpressionType::Tuning, 0.6)?;   // 0.5 = centered
plugin.note_off(id)?;
```

MIDI the plugin emits is available from `take_output_midi`. Guide: [Send MIDI](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/send-midi.md).

### Automate with sample accuracy

`set_parameter_at` applies a value at a frame offset inside the next block, and
`set_parameter_batch` applies a bounded slice of `(id, value, sample_offset)` changes atomically
(including a single IPC round trip under process isolation), so automation does not quantize to
block boundaries.

```rust
plugin.start_processing()?;
plugin.set_parameter_at(cutoff.id, 0.8, 256)?;
```

Guide: [Sample-accurate automation](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/sample-accurate-automation.md).

### Render offline

`render_to_wav` runs the plugin without an audio device and writes the result to a WAV file.

```rust
use vst3_host::{midi::{MidiChannel, MidiEvent}, simple};

let mut plugin = simple::load_plugin("/Library/Audio/Plug-Ins/VST3/Dexed.vst3")?;
let note = MidiEvent::NoteOn { channel: MidiChannel::Ch1, note: 60, velocity: 100 };
simple::render_to_wav(&mut plugin, 2.0, &[note], "out.wav")?;
```

To render with your own block loop, build an `AudioBuffers` and call `Plugin::process_audio`.
Guide: [Use a custom audio backend](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/custom-audio-backend.md#driving-the-plugin-yourself).

### Host an effect on live input

```rust
let plugin = simple::load_plugin("/Library/Audio/Plug-Ins/VST3/ValhallaSupermassive.vst3")?;
let audio = simple::play_with_input(plugin)?;   // default input -> plugin -> default output
```

Guide: [Play a plugin through an audio device](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/play-a-plugin.md).

### Save and restore state

```rust
let state: Vec<u8> = plugin.save_state()?;      // the plugin's own serialized state
plugin.load_state(&state)?;

plugin.save_vstpreset("lead.vstpreset")?;       // the standard .vstpreset file format
plugin.load_vstpreset("lead.vstpreset")?;
```

Guide: [Save and restore plugin state](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/save-and-restore-state.md).

### Contain plugin crashes

With process isolation the plugin runs in a `vst3-host-helper` child process (or re-execs your
own signed application binary via `self_hosted_helper()` + `maybe_run_helper_from_args()`).
`Plugin` is the same type either way; control calls cross a version-negotiated JSON pipe and
audio can optionally use the bounded zero-allocation shared-memory transport
(`with_realtime_ipc(true)`).

```rust
use vst3_host::{Error, Vst3Host};

let mut host = Vst3Host::builder().with_process_isolation(true).build()?;
let mut plugin = host.load_plugin("/Library/Audio/Plug-Ins/VST3/SomePlugin.vst3")?;

if let Err(Error::PluginCrashed) = plugin.get_parameters() {
    plugin.recover()?;   // respawn the child process and reload the plugin
}
```

Isolation is opt-in; the default load path is in-process. Guide:
[Isolate plugin crashes](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/isolate-plugin-crashes.md).

### Show the plugin's editor

```rust
use std::sync::{Arc, Mutex};
use vst3_host::{simple, PluginWindow};

let plugin = Arc::new(Mutex::new(simple::load_plugin("/Library/Audio/Plug-Ins/VST3/Dexed.vst3")?));
let mut window = PluginWindow::new(plugin.clone());
window.open()?;      // creates a native window and attaches the plugin's editor
// Each UI frame: window.service_platform_events()?;
window.close();      // also runs on drop
```

Call `service_platform_events()` once per frame while open to apply plugin-initiated resizes,
Windows DPI/timer events, and Linux/X11 `WM_DELETE_WINDOW` and XEmbed events. To avoid
speculative `createView` calls during load/discovery for sensitive plugins, opt into
`Vst3Host::builder().probe_editor_on_load(false)`.

With the `native-embed` feature (no `egui` required; implied by `egui-widgets`), `EmbeddedEditor`
places the editor inside any `raw-window-handle` host window with focus, visibility, and keyboard
ownership helpers. Guide: [Open or embed a plugin editor](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/open-plugin-editor.md).

### Play without a lock on the audio thread

`simple::play` and `Vst3Host::play` keep the plugin behind a mutex that the audio callback
takes. `play_realtime` moves the plugin onto the audio thread and controls it through
lock-free queues, so the callback never waits on your control code.

```rust
use vst3_host::{midi::{MidiChannel, MidiEvent}, Vst3Host};

let mut host = Vst3Host::new()?;
let plugin = host.load_plugin("/Library/Audio/Plug-Ins/VST3/Dexed.vst3")?;
let mut audio = host.play_realtime(plugin, 1024)?;   // 1024: capacity of the command queue

audio.control().send_midi(MidiEvent::NoteOn {
    channel: MidiChannel::Ch1,
    note: 60,
    velocity: 100,
});
```

Guide: [Play without locking the audio thread](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/realtime-playback.md).

### Meter the output

```rust
let levels = audio.lock().get_output_levels();
for (i, ch) in levels.channels.iter().enumerate() {
    println!("ch{i}: peak {:.1} dB, rms {:.1} dB", ch.peak_db(), ch.rms_db());
}
```

`PeakMeter` and `RmsWindow` add the falling-bar and peak-hold ballistics a UI meter needs.
Guide: [Monitor audio levels](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/monitor-audio-levels.md).

## How it fits together

| Concept | What to know |
| --- | --- |
| `Plugin` | The loaded plugin: parameters, MIDI, state, processing, editor. Returned as the same type for in-process and isolated plugins. |
| Two entry points | `simple` is one-call helpers with sensible defaults. `Vst3Host::builder()` configures sample rate, block size, isolation and scan paths. |
| Two audio paths | Mutex path (`play`): any thread can call into the plugin with `lock()`. Lock-free path (`play_realtime`): the audio thread owns the plugin and you send commands. |
| Threads | Load plugins and drive their editors from one thread (the main thread on macOS). `process_audio` is the only call that belongs on the audio thread. See the [threading model](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/explanation/threading.md). |
| Errors | Fallible calls return `vst3_host::Result<T>`. A plugin that dies under isolation returns `Error::PluginCrashed`. |
| Safety boundary | Every `unsafe` block and COM pointer sits in `vst3-host/src/internal/`. |

The [architecture guide](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/explanation/architecture.md) covers the layering, and the
[VST3 primer](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/explanation/vst3-primer.md) covers the plugin model if VST3 is new to you.

## Platform support

| | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Load plugins, process audio | Exercised against third-party plugins | CI with the bundled test synth | CI with the bundled test synth |
| `PluginWindow` (standalone editor) | Yes | Win32 (per-monitor DPI & timer servicing) | X11/XCB with XEmbed 0.5 & `IRunLoop` (Wayland returns an error) |
| `EmbeddedEditor` (native) | Yes | Implemented, not covered by CI | Implemented (X11), not covered by CI |
| Process isolation (incl. editors & SHM RT IPC) | Exercised (incl. TestSynth editor + SHM) | Helper editors & SHM implemented, cross-compile verified | Exercised under Xvfb (incl. TestSynth editor + SHM) |

Default scan folders: macOS `/Library/Audio/Plug-Ins/VST3` and `~/Library/Audio/Plug-Ins/VST3`;
Windows `C:\Program Files\Common Files\VST3`; Linux `/usr/lib/vst3`, `/usr/local/lib/vst3`
and `~/.vst3`. Details and build requirements: [Platform support](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/reference/platform-support.md).

## Cargo features

| Feature | Default | Enables |
| --- | --- | --- |
| `cpal-backend` | yes | `CpalBackend`, `simple::play`, `Vst3Host::play` and `play_realtime` |
| `process-isolation` | yes | Out-of-process hosting, `realtime_ipc` shared-memory transport, self-reexec helper runtime, and the `vst3-host-helper` binary |
| `native-embed` | no | `EmbeddedEditor`, `EditorRect`, `EditorFocusController` via `raw-window-handle` (MSRV 1.85 compatible) |
| `egui-widgets` | no | Optional `egui` integration (implies `native-embed`; requires Rust 1.92 or newer) |
| `midi-input` | no | `midi_input`: bind a hardware or virtual MIDI port to a running stream |

Turn off the defaults with `default-features = false` and supply your own
[audio backend](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/how-to/custom-audio-backend.md). See [Feature flags](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/reference/feature-flags.md).

## Examples

Run from a checkout. Replace the path with a plugin you have installed.

| Example | Command | Shows |
| --- | --- | --- |
| `play_synth` | `cargo run -p vst3-host --example play_synth -- /path/to/synth.vst3` | Load and play a note |
| `plugin_scanner` | `cargo run -p vst3-host --example plugin_scanner` | Discovery, with and without isolation |
| `list_classes` | `cargo run -p vst3-host --example list_classes -- /path/to/plugin.vst3` | Class listing without instantiation |
| `isolated_host` | `cargo run -p vst3-host --example isolated_host -- /path/to/plugin.vst3` | Driving a plugin in a child process |
| `editor_smoke` | `cargo run -p vst3-host --example editor_smoke -- /path/to/plugin.vst3` | Open, service and close an editor window |
| `embedded_editor` | `cargo run -p vst3-host --example embedded_editor --features egui-widgets` | Editor inside an egui window |

`vst3-inspector` is a complete egui application built only on the public API: it browses
plugins, loads them, edits parameters, plays MIDI and shows editors. Start it with `just inspector`.

## Documentation

| | |
| --- | --- |
| [Getting started](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/tutorials/getting-started.md) | Load and hear a plugin, step by step |
| [How-to guides](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/README.md#how-to-guides--solve-a-specific-task) | Discovery, playback, parameters, MIDI, state, editors, isolation, troubleshooting |
| [Reference](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/README.md#reference--look-something-up) | API map, feature flags, platform support, plugin compatibility |
| [Explanation](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/README.md#explanation--understand-how-it-works) | Architecture, audio model, threading, process isolation |
| [docs.rs](https://docs.rs/vst3-host) | Full API |

## Development

The workspace has two members: `vst3-host` (the library) and `vst3-inspector` (the GUI app).
Common tasks are in the [`justfile`](https://github.com/HelgeSverre/rust-vst3-host/blob/main/justfile):

```bash
just build       # cargo build --workspace
just test        # cargo test --workspace --all-features
just check       # fmt-check + clippy + test
just selftest    # headless: discover, load, render audio through a plugin
just play        # play a note through a plugin
```

Tests render audio into memory and never open an audio device. The hardware playback tests
are opt-in; see [Testing](https://github.com/HelgeSverre/rust-vst3-host/blob/main/docs/reference/testing.md).

## License

MIT. See [LICENSE](https://github.com/HelgeSverre/rust-vst3-host/blob/main/LICENSE).
