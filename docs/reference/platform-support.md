# Platform support

| Platform | Loading & audio | Plugin editor window | Notes |
| --- | --- | --- | --- |
| macOS | Working, exercised against real third-party plugins and the bundled TestSynth | Standalone window + native embedded (`PluginWindow`, `EmbeddedEditor`) + isolated helper editor | Primary development platform. |
| Windows | Builds + tested in CI and on Windows Server 2022 with the bundled TestSynth/TestEffect (incl. x86/x64/ARM64/ARM64EC/ARM64X PE selection & EcoQoS opt-out) | Standalone window exercised in CI (per-monitor DPI chrome + bounded `WM_TIMER` servicing); isolated helper editor + SHM RT IPC verified on Windows Server 2022; embedded editor implemented (`AttachThreadInput` cross-thread support) | Loading uses the Win32 module path with shared canonical-path leases. |
| Linux | Builds + tested in CI with the bundled TestSynth (keeps unloaded `.so` modules mapped to avoid plugin-thread exit segfaults) | X11/XCB standalone window with XEmbed 0.5 + host-context `IRunLoop` + buffered X11 servicing + isolated helper editor exercised under Xvfb; embedding implemented | Native editor support requires X11/XCB; Wayland handles are unsupported. |

CI builds and tests all three platforms. It builds the repository's TestSynth VST3 fixture
and opens its editor on macOS, Windows, and Linux (under Xvfb), including XEmbed lifecycle
and resize-handshake regression tests. Third-party-plugin compatibility is still primarily
exercised on macOS; the CI fixture is not a guarantee that every vendor plugin works on every
platform.

- **Native editor embedding** (`EmbeddedEditor`, feature `native-embed` / `egui-widgets`) is implemented for macOS, Windows, and
  Linux/X11. macOS is verified interactively; the Windows and Linux embedding paths remain
  experimental. Wayland window handles return an error.
- **Process isolation** (sidecar `vst3-host-helper` or opt-in self-reexec mode, protocol v2
  handshake, isolated standalone editors, and opt-in bounded shared-memory realtime audio
  transport via `realtime_ipc`) is exercised end-to-end on macOS, Linux (under Xvfb), and
  Windows Server 2022 (including helper crash recovery and output-MIDI parity).

> **Windows/Linux third-party plugins.** CI opens the bundled TestSynth editor through the
> Win32 and X11/XCB standalone-window paths. Broader real-world plugin coverage is still
> needed. Building on Linux requires the `libxcb` development headers.

## Default plugin scan directories

| Platform | Directories |
| --- | --- |
| macOS | `/Library/Audio/Plug-Ins/VST3`, `~/Library/Audio/Plug-Ins/VST3` |
| Windows | `C:\Program Files\Common Files\VST3`, `C:\Program Files (x86)\Common Files\VST3` |
| Linux | `/usr/lib/vst3`, `/usr/local/lib/vst3`, `~/.vst3` |

Add your own with `Vst3Host::builder().add_scan_path(...)`.

## Build requirements

- No VST3 SDK needed. The `vst3` dependency (0.3) ships pre-generated bindings, so a plain
  `cargo build` works — there is no `VST3_SDK_DIR` and no submodule to initialize.
- `libclang` is required at build time for `cpal`'s `coreaudio-sys` (macOS) and `alsa-sys`
  (Linux, which also needs the ALSA + libxcb dev headers).
- Audio output requires a working device; `play` opens the system default.
