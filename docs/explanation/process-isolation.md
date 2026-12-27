# Process isolation

A VST3 plugin is third-party native code running in your address space. A bug in it can
crash your whole application. Process isolation runs the plugin in a separate process, so a
crash is contained: the helper dies, your app gets an `Err`, and you carry on.

## How it works

When you build a host with `with_process_isolation(true)`, `load_plugin` spawns the
`vst3-host-helper` binary and returns a `Plugin` backed by `IsolatedPluginImpl` instead of
the usual in-process implementation. Every call you make — `set_parameter`, `send_midi_*`,
`process_audio`, `start_processing` — is serialized to a command, sent to the helper over
its stdin, and answered over stdout.

```
your app                          helper process
────────                          ──────────────
Plugin (IsolatedPluginImpl)  ──>  reads HostCommand from stdin
  send_command(JSON) ───────────> drives a real in-process Plugin
  <──────────── HostResponse(JSON)  (the same PluginImpl path)
```

The helper is a thin wrapper around the library's own public `Plugin` API. That's a
deliberate choice: the isolated path reuses the exact, tested in-process code rather than
a second VST3 implementation that could drift out of sync. The command and response enums
([`HostCommand`](https://docs.rs/vst3-host/latest/vst3_host/process_isolation/enum.HostCommand.html),
[`HostResponse`](https://docs.rs/vst3-host/latest/vst3_host/process_isolation/enum.HostResponse.html))
live in the library and are shared by both sides.

On macOS, Windows, and Linux, the helper separates control/GUI ownership from audio
processing: the OS main thread owns the platform UI loop (AppKit `NSApplication` on macOS,
STA COM/OLE + Win32 message pump on Windows, and lazy X11/XCB + VST3 `IRunLoop` servicing
on Linux), `Plugin` lifecycle, `ControlLink`, and standalone `PluginWindow` editors. The
stdin worker executes JSON audio blocks directly without waiting on the UI thread and
forwards control/GUI commands to the main loop. On other platforms commands run on the main
stdin thread and native editor windows remain unsupported.

## Crash and hang containment

Responses are read on a background thread and delivered over a channel, so a call can wait
with a deadline (5 seconds by default):

- **Crash** — the helper's stdout closes; the next call returns an error instead of
  hanging.
- **Hang** — if the plugin stops responding, the call times out, the helper is killed, and
  you get a timeout error rather than a permanently blocked thread.

## Configuring the helper

Several builder options tune the isolated path; all of them are honored on the initial load
and on [`Plugin::recover()`](#recovery):

```rust
use std::time::Duration;
use vst3_host::{HelperStderrMode, Vst3Host, DEFAULT_DIAGNOSTIC_STDERR_BYTES};

let host = Vst3Host::builder()
    .with_process_isolation(true)
    // Slower plugins may need longer than the 5s default before a call is treated as hung.
    .response_timeout(Duration::from_secs(15))
    // Loading large sample libraries or serializing state gets its own longer deadline.
    .slow_command_timeout(Duration::from_secs(60))
    // Point at a helper binary in a non-standard location instead of the heuristic search.
    .helper_path("/opt/myapp/bin/vst3-host-helper")
    // Optionally capture a bounded tail of helper stderr instead of inheriting host stderr.
    .helper_stderr_mode(HelperStderrMode::CaptureBounded {
        max_bytes: DEFAULT_DIAGNOSTIC_STDERR_BYTES,
    })
    .build()?;
```

- **`response_timeout`** — how long a single command waits before the helper is declared hung
  and killed. Defaults to 5 seconds. Only affects isolated loads.
- **`slow_command_timeout`** — separate deadline for slow commands (`LoadPlugin`, `SaveState`,
  `LoadState`, program/unit data). Defaults to 30 seconds (`DEFAULT_SLOW_COMMAND_TIMEOUT`) and
  is never shorter than `response_timeout`.
- **`helper_path`** — an explicit path to the `vst3-host-helper` sidecar binary, overriding
  the default search (executable dir, then common `target/` locations). The
  `VST3_HOST_HELPER_PATH` environment variable does the same. A configured path that doesn't
  exist fails fast with a clear error rather than silently falling back to the search.
- **`helper_stderr_mode`** — controls helper `stderr` diagnostics (`Inherit` by default,
  `Null`, or `CaptureBounded { max_bytes }` to retain a bounded rolling tail in memory without
  injecting raw plugin stderr into host error strings).

### Self-hosted helper re-exec (for packaged / code-signed apps)

The standalone `vst3-host-helper` sidecar remains the default. Packaged or code-signed hosts
that prefer not to ship and locate a separate helper binary can opt into re-executing their
own signed executable with a fixed private argument:

```rust
fn main() {
    // Must run before any GUI or normal application startup.
    if vst3_host::maybe_run_helper_from_args() {
        return;
    }

    let host = vst3_host::Vst3Host::builder()
        .with_process_isolation(true)
        .self_hosted_helper()
        .build()
        .unwrap();
    // ...
}
```

Use `self_hosted_helper_with_args(...)` + `maybe_run_helper_with_args(...)` for custom private
arguments, or `self_hosted_helper_executable(...)` to point at an explicit packaged binary.
Empty argument lists are rejected at `build()` time so the child cannot recursively launch
another GUI instance.

### Protocol handshake, versions, and helper generations

Every freshly spawned helper must complete a mandatory `HostCommand::Hello` /
`HostResponse::Hello` handshake before any plugin command is accepted:

- Host and helper must agree on `PROCESS_ISOLATION_PROTOCOL_VERSION` (currently `2`;
  releases up to `0.12.0` spoke an unversioned protocol without a handshake).
- The helper must advertise all bits in `PROCESS_ISOLATION_REQUIRED_CAPABILITIES`; additional
  optional capability bits are accepted.
- Mixing an incompatible or legacy helper fails deterministically with
  `IsolationError::ProtocolMismatch` and immediately terminates the child instead of
  misdecoding commands or waiting on a timeout.
- Typed `TransientOverload` and `UnsupportedCommand` responses remain distinct from terminal
  helper failures (`Crashed`, `Timeout`, `NotRunning`, `ProtocolMismatch`), so transient
  backpressure does not mark the helper dead or trigger crash recovery.
- Each spawned helper instance receives a monotonic `HelperGeneration`. When a helper suffers
  a terminal failure or is replaced by recovery, its generation advances and any deferred
  operations captured for older generations (as well as stale output events and editor state)
  are invalidated so they can never replay into the newly recovered helper.
- Optional capability bits in `Hello` negotiate platform features without breaking protocol v2
  compatibility: `PROCESS_ISOLATION_CAP_REALTIME_IPC` advertises bounded shared-memory
  realtime audio transport and `PROCESS_ISOLATION_CAP_NATIVE_GUI` advertises helper-owned
  native editor window support.

### Bounded shared-memory realtime audio transport

For lower IPC overhead and zero host-side heap allocations on the audio callback, opt into
the bounded shared-memory data plane (`vst3_host::realtime_ipc`, requires the
`process-isolation` feature):

```rust
use std::time::Duration;
use vst3_host::{RealtimeTransportConfig, Vst3Host};

let host = Vst3Host::builder()
    .with_process_isolation(true)
    .with_realtime_ipc(true)
    .realtime_ipc_config(RealtimeTransportConfig::for_plugin(2, 2, 512))
    .realtime_ipc_deadline(Duration::from_millis(50))
    .build()?;
```

- **Fixed-shape, versioned layout**: bus counts, channel counts, frame counts, timestamped
  MIDI slots, and sample-accurate parameter slots are capped by explicit compile-time
  ceilings (`MAX_RT_BUSES`, `MAX_RT_CHANNELS`, `MAX_RT_FRAMES`, `MAX_RT_INPUT_MIDI`,
  `MAX_RT_OUTPUT_MIDI`, `MAX_RT_INPUT_PARAMS`, `MAX_RT_OUTPUT_PARAMS`) and verified by both
  host and helper on attachment.
- **Independent control transport**: control, state, and GUI commands continue over the
  existing JSON stdin/stdout pipe while a dedicated helper audio worker services shared-memory
  audio blocks.
- **Zero-allocation hot path & clean failure semantics**: the host audio callback performs no
  heap allocations — including on deadline timeouts (`Error::PluginTimeout`), helper crashes
  detected via stdout EOF or closed mapping state (`Error::PluginCrashed`), or stale
  sequence/generation replies. On `Plugin::recover()`, the host tears down the old mapping and
  attaches a fresh mapping bound to the new `HelperGeneration`.
- **Supported platforms & automatic fallback**: supported on Unix (macOS and Linux via `0600`
  temp-file-backed `MAP_SHARED` `mmap`) and Windows (named pagefile-backed `CreateFileMappingW`
  with auto-reset Win32 events). Unsupported platforms, helpers that do not advertise
  `PROCESS_ISOLATION_CAP_REALTIME_IPC`, or individual blocks exceeding the fixed shared-memory
  capacity fall back cleanly to the JSON pipe audio path.
- **Scope of RT claims**: this removes host-side IPC allocations and JSON serialization
  overhead, but cannot guarantee hard-realtime behavior inside third-party plugin DSP running
  in the helper process.

## Why it's opt-in, not the default

The headline vision was "isolation by default," but defaulting it on has a real cost:
isolation needs the `vst3-host-helper` binary to be present wherever your app runs. For a
library consumed by other crates, that binary isn't automatically shipped to the end user's
machine. So the runtime default stays in-process, and isolation is something you opt into
(and ship the helper for) when crash containment matters more than the extra moving part.

The `process-isolation` feature is on by default so the helper *builds* without extra
flags — but loading is in-process unless you call `with_process_isolation(true)`.

Parameters, audio, plugin state (`save_state`/`load_state`), **MIDI the plugin emits**
(`take_output_midi`), **per-note expression / MPE** (`note_on` / `send_note_expression`),
**runtime reconfiguration** (`reconfigure`, `set_process_mode`), **bus arrangements**
(`bus_arrangements` / `set_bus_arrangements`), **units and program lists** (`get_units`), and
**latency / tail / MIDI-CC mapping** (`latency_samples`, `tail_samples`,
`midi_cc_to_parameter`) all marshal across the boundary, so an isolated `Plugin` behaves like
an in-process one for those. Transport position, MIDI Mapping 2/Learn 2, keyswitch
metadata, and bus activation notifications use the same protocol as well.

## Recovery

A dead or hung helper surfaces as a typed `Error::PluginCrashed` / `Error::PluginTimeout`
(never a hang or a host crash). `Plugin::recover()` respawns the helper and reloads the
plugin; it's explicit (not inline) so the expensive respawn stays off the audio thread. See
[Isolate plugin crashes](../how-to/isolate-plugin-crashes.md).

## Current limits

- **Cross-process editor embedding is not supported** — standalone native editor windows work
  across the isolation boundary on macOS, Windows, and Linux (the helper owns a `PluginWindow`
  on its UI thread and supports open, resize, focus, idle/run-loop servicing, user-close
  signaling via `WM_CLOSE`/`WM_DELETE_WINDOW`, and clean teardown), but the window lives in the
  helper process rather than parented inside your host window (`EmbeddedEditor` remains
  in-process).
- **Recovery loses live state** — `recover()` reloads from the default state; re-apply
  parameters/preset with `save_state`/`load_state` if you need them preserved.
- **IPC overhead per audio block** — the default isolation path marshals each block as JSON
  over the pipe. Opt into `with_realtime_ipc(true)` for the bounded shared-memory data plane
  when lower latency and zero host callback allocations matter; third-party plugin DSP in the
  helper still runs outside hard-RT guarantees.

See [Isolate plugin crashes](../how-to/isolate-plugin-crashes.md) for the how-to.
