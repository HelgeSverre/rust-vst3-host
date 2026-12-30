# Changelog

All notable changes to `vst3-host` are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project aims to follow
[Semantic Versioning](https://semver.org/) (pre-1.0: new features bump the minor version).

## [Unreleased]

### Fixed

- Fixed a segfault in `GetPluginFactory` when a JUCE plugin such as TICK 0.6.0 is loaded again
  after its last instance was dropped
  ([#70](https://github.com/HelgeSverre/rust-vst3-host/issues/70)). Each loaded module now
  retains one factory reference. On Linux/Android and with the standard macOS CFBundle
  loader, the initialized module, its factory, and its host context stay resident until
  process exit instead of running `ModuleExit` / `bundleExit` when the last instance or
  discovery probe drops. Windows and the macOS private-namespace loader still unload on the
  last drop.

### Added

- `unload_idle_modules()` unloads every module that stayed resident and is no longer in use,
  releasing its factory and running `ModuleExit` / `bundleExit`. Call it at shutdown after
  dropping every plugin.
- `Vst3HostBuilder::in_process_discovery` forces `discover_plugins` to introspect in-process.

### Changed

- `Vst3Host::discover_plugins`, `discover_plugins_with_callback`, and
  `simple::discover_plugins` now introspect each plugin through the `vst3-host-probe` child
  process when that binary can be located. A plugin that crashes or hangs is skipped, and no
  scanned module stays loaded in the host. Without the probe they introspect in-process as
  before.

## [0.13.1] - 2026-12-29

### Fixed

- Fixed a hang when loading or inspecting plugins such as TICK 0.6.0 on Linux
  ([#69](https://github.com/HelgeSverre/rust-vst3-host/issues/69)). For bundles without
  `moduleinfo.json`, default loads, loads by current class ID, and detailed discovery now
  initialize the audio component before querying runtime compatibility. If the optional
  query fails, these operations continue without mappings. Restoring a retired class ID
  still checks compatibility before selecting the replacement component.

## [0.13.0] - 2026-12-27

### Breaking Changes / Upgrade Notes

- **Process isolation protocol v2:** `vst3-host` now performs a mandatory `Hello` version/capability handshake on helper startup. Downstream apps using `process-isolation` must rebuild/ship a matching `0.13.0` `vst3-host-helper` binary (or adopt the new self-hosted re-exec mode via `Vst3HostBuilder::self_hosted_helper()`).
- **Struct/enum additions:** `Parameter` gained `pub is_list: bool`; `HostCommand::NoteOn` gained `tuning_cents: f32`; `HostCommand`, `HostResponse`, and `IsolationError` are now marked `#[non_exhaustive]` alongside `Error`.

### Added

- **Linux/X11 XEmbed 0.5 & host-context `IRunLoop`** ([#26], [#34], [#35]):
  - `PluginWindow` implements the XEmbed 0.5 embedder handshake on Linux (`_XEMBED` / `_XEMBED_INFO`), adopting child windows created or reparented asynchronously after `attached()`, tracking `XEMBED_MAPPED`, forwarding focus transitions, and using checked XCB requests so transient child windows cannot disrupt event polling. Added `x11_child_probe` example and live Xvfb XEmbed assertions in `editor_smoke`.
  - `HostApplication` exposes `Steinberg::Linux::IRunLoop`, sharing an ownership-tagged registry with `HostPlugFrame` serviced through `Plugin::service_run_loop` / `ControlLink::service_run_loop`.
  - X11 connection file descriptors are classified at registration and serviced once per tick even when `poll()` reports no unread socket bytes (draining userspace-buffered XCB/VSTGUI events) without spinning non-X11 descriptors.
- **Decoupled native editor embedding & focus ownership** ([#36]):
  - Added the MSRV-1.85-compatible `native-embed` feature (`raw-window-handle` without `egui`), with `egui-widgets` enabling `native-embed` for backwards compatibility and adding `egui::Rect` <-> `EditorRect` conversions.
  - Added `EditorFocusController` (`EditorFocusPolicy`, `KeyboardOwner`, `EditorKeyEvent`, `KeyRoute`, `KeyRelease`) and scoped native focus, visibility, bring-to-front, and key-routing hooks on `EmbeddedEditor` across macOS, Windows, and Linux/X11.
- **Cross-platform isolated editors, protocol v2, self-reexec, and shared-memory RT IPC** ([#37], [#41], [#42], [#50]):
  - Added native standalone editor windows in process-isolated Windows and Linux helpers alongside macOS, with separated UI/control thread ownership, user close signaling, and resize/focus/service IPC commands.
  - Added bounded, zero-allocation shared-memory realtime audio transport (`vst3_host::realtime_ipc`, opt-in via `Vst3HostBuilder::with_realtime_ipc(true)`) with 64-byte-aligned fixed-shape layouts, capability negotiation, deadlines, stale-generation rejection, crash recovery, and automatic JSON fallback.
  - Added mandatory protocol v2 `Hello` version/capability negotiation, monotonic `HelperGeneration` tracking, typed `IsolationError` (separating `TransientOverload` from terminal failures), and generation-invalidated `DeferredCommandQueue`.
  - Added opt-in self-hosted executable re-exec helper mode (`Vst3HostBuilder::self_hosted_helper`, `maybe_run_helper_from_args`, `run_helper_process`), configurable slow-command timeout, and bounded helper `stderr` capture (`HelperStderrMode`).
- **Full host-owned `ProcessContext`, tuned note-on, and bounded MIDI release guarantees** ([#38], [#39], [#40]):
  - Added `TimeSignature` (up to `1/32`), `TransportCycle`, `TransportValidity`, `TransportState`, monotonic `continuous_time_samples`, `set_transport_state`, `set_recording`, `set_cycle`, and `set_bar_position` across `Plugin`, `RtControl`, `AudioHandle`, and process isolation.
  - Added validated note-on tuning in cents (`note_on_tuned`, `send_midi_note_tuned`) with exact release semantics and isolation parity.
  - Added `Error::MidiQueueFull`, `Plugin::reset_processing()`, and bounded `NoteReleaseTracker` guaranteeing release capacity accounting before accepting notes and preserving FIFO panic/release retries under queue saturation.
- **Live bus topology, borrowed planar/in-place audio, and lazy editor probing** ([#46], [#47], [#48]):
  - Added `BusType`, `AudioBusInfo`, `EventBusInfo`, `EventBusLayout`, `PluginBusTopology`, `HostingMode`, `ControllerArchitecture`, `SamplePrecision`, `PluginCapabilities`, `PluginMetadata`, and `Plugin::refresh_metadata()`.
  - Added borrowed planar and safe zero-copy in-place bus processing (`PlanarAudioBuffers`, `PlanarInPlaceBuffers`, `Plugin::process_planar`, `Plugin::process_planar_in_place`, `Plugin::supports_in_place_processing`).
  - Added opt-in `EditorProbePolicy::Lazy` (`Vst3HostBuilder::probe_editor_on_load(false)`, `DiscoveryOptions`, `EditorCapability`) to avoid speculative `createView` calls during discovery and plugin load.
- **Parameter feedback, `ControlLink` text/state handles, parameter mirror, and list/batch API** ([#31], [#43], [#51], [#55]):
  - Delivered processor `outputParameterChanges` to the plugin's edit controller on the control thread while keeping host observers and editor gestures independent.
  - Extended `ControlLink` with lock-free-of-`Plugin` `format_parameter`, `parse_parameter`, `get_parameter`, `get_parameters`, `capture_state`, `save_state`, and `capture_controller_state` (with single-component processing safety).
  - Separated bounded sample-accurate parameter point queues (with same-offset coalescing and `reserve_input_parameters` / `input_parameter_refusals`) from a lock-free latest-value `ParameterMirror` with restore-revision ordering.
  - Exposed `Parameter::is_list` (`kIsList`) and added atomic bounded batch parameter updates (`ParameterChange`, `Plugin::set_parameter_batch`, `RtControl::set_parameter_batch`, single-roundtrip `HostCommand::SetParameterBatch`).
- **Opt-in direct `IConnectionPoint` policy for yabridge** ([#49]):
  - Added `Vst3HostBuilder::connection_policy(ConnectionPolicy::Direct)` while keeping safe `ConnectionPolicy::Proxy` as the default.

### Changed

- **Hot-path audio, parameter, and IPC performance**:
  - Made `Plugin::process_planar` and `Plugin::process_planar_in_place` strictly zero-allocation in steady state by validating borrowed bus layouts directly against active `AudioBusBuffers` instead of allocating temporary `AudioBusLayout` vectors per block (verified by `alloc_tests`).
  - Replaced per-chunk full-table `ParameterMirror` atomic scans with a lane-level `dirty_consumers` gate and compact per-consumer `AtomicU64` dirty bitsets (with 64-byte aligned slots), reducing idle audio-thread drains to a single atomic load.
  - Fused `AudioLevels` peak + RMS computation into a single 4-way unrolled pass, switched `Plugin::process_*` level updates to non-blocking `try_lock` when no audio callback is registered, switched `ParameterAutomation::value_at_time` to `O(log N)` binary search (`partition_point`), added atomic fast paths to `HostEventList`/`ParameterChanges`, added a single-chunk event clamping fast path, frame-scoped `clear_outputs(frames)`, O(1) `MidiMappingCache` lookup, `swap_remove` in `NoteReleaseTracker::note_off`, 64-byte cache-line separation in `realtime_ipc::SharedHeader`, coalesced `DataExchangeState` worker wakeups, and single-pass module inspection in `get_detailed_plugin_info_with_options`.
  - Added a zero-dependency micro-benchmark suite (`vst3-host/benches/hot_paths.rs`), extracted `internal::parameter_mirror` from `plugin_impl.rs`, and added `just clean` to `justfile`.

### Fixed

- **Empty main-bus speaker arrangement negotiation & Windows platform hardening**:
  - Proposed stereo (`SpeakerArrangement::STEREO`) during default `setBusArrangements` negotiation when a plugin advertises an empty (`0`) main-bus arrangement, fell back from zero-channel `getBusInfo` to `getBusArrangement`, and allocated stereo fallback buffers for active zero-channel buses so plugins cannot dereference a null channel-pointer array on `process()`.
  - Opted the Windows process-isolation helper (`run_helper_process`) out of Windows 11 EcoQoS background power throttling via `SetProcessInformation(ProcessPowerThrottling)`.
  - Attached and cleanly detached cross-thread input (`AttachThreadInput`) for Windows `EmbeddedEditor` child `HWND`s when the host parent window belongs to a different UI thread.
  - Marked `HostCommand`, `HostResponse`, and `IsolationError` `#[non_exhaustive]` alongside `Error` so future `0.13.x` protocol and error additions stay SemVer-compatible.
- **Self-referencing `Compatibility` class IDs** ([#68]):
  - Skip only the self-referencing `Old` ID (with a warning) when a plugin's `moduleinfo.json` or runtime `IPluginCompatibility` JSON lists a class's own UID in `Old`, preserving all sibling valid predecessor IDs instead of rejecting the plugin or discarding the entire compatibility entry.
- **Concurrency, COM, focus, and isolation lifecycle hardening**:
  - Gated concurrent `ControlLink` COM calls and `CacheRebuild::build` behind an in-flight `ControlCallGate` drained by `PluginImpl::drop` before `terminate_component()` and module unload, eliminating a use-after-terminate / use-after-unload race.
  - Guarded `HostAttributeList::getString` against `size_in_bytes < 2` (preventing an out-of-bounds UTF-16 NUL write).
  - Filtered Linux XEmbed `FocusIn`/`FocusOut` events for `NotifyDetail::Inferior` and `NotifyMode::Grab`/`Ungrab`, prevented transient secondary child windows from clobbering the tracked XEmbed client, and cleared stale Windows `HWND` close/DPI entries and orphaned macOS `NSView` subviews on editor-open errors.
  - Suppressed OS `is_repeat` key-downs in `EditorFocusController::on_key_down` after synthetic focus-change/hide/teardown releases so repeats cannot re-arm stuck keys.
  - Kept `IsolatedPluginImpl::generation()` synchronized with `PluginHostProcess::generation()` across recovery, checked recovery replay errors (including `StartProcessing`), replayed `SetBusArrangements` and `SetBusActive` overrides on recovery, and wired shared-memory realtime transport faults into `kill_for_fault()` so `auto_recover` recovers cleanly instead of stranding `process()`.
  - Checked `set_component_active(false)` failures across all lifecycle transitions, prevented duplicate `controller.setState` on single-component plugins in `load_state_with_context`, closed the delayed host-input vs preset-refresh race in `ParameterMirror`, fixed `ConnectionProxy` close-race drop double-counting and rollback cleanup, released pending `IContextMenuTarget` refs before `terminate()`, validated `self.is_valid()` in `TimeSignature::bar_start_music`, and added missing `required-features = ["cpal-backend"]` for `parameter_automation` and `trance_timeline_gui` examples.
- **Plugin factory lifetime through teardown** ([#28], contributed by [SaadAttieh]):
  - Kept the `IPluginFactory` COM reference alive on `PluginImpl` until after component/controller teardown and release, immediately before the module is unloaded. Closing a Waves plugin (`WaveShell1-VST3 14.19` on Windows) previously often crashed with an access violation when `terminate()` touched the already-released factory.
- **Linux unload segfaults & shared module leases** ([#27], [#29]):
  - Kept loaded Linux `.so` modules mapped across unload after `ModuleExit` so plugin background threads outliving `ModuleExit` never fault on unmapped code, and joined the `vst3-data-exchange` worker inside `DataExchangeState::shutdown()` before module drop.
  - Shared VST3 module leases per canonical binary path with a retained module-scoped `ModuleHostContext` across instances so scans/probes or secondary classes cannot unload active code or drop factory host context prematurely.
- **Safe foreground VST3 Data Exchange servicing** ([#32]):
  - Added bounded, zero-copy foreground Data Exchange pumping during `service_host_requests` / `ControlLink::service` without holding lifecycle locks across vendor callbacks.
- **Bounded off-thread `IConnectionPoint` snapshots & `IBStream::read` EOF verification** ([#33], [#44]):
  - Bounded off-thread `ConnectionProxy::notify` by total payload bytes and count using a lock-free `ArrayQueue` + non-waiting `try_lock` + flat arena buffer recycling + overflow stats.
  - Verified and pinned Steinberg-compliant `MemoryStream::read` EOF semantics (`kResultOk` with 0 bytes read) with zero-copy direct reads and comprehensive boundary tests.
- **Windows per-monitor DPI chrome sizing & bounded `WM_TIMER` servicing** ([#45]):
  - Dynamically resolved `AdjustWindowRectExForDpi` (falling back to `AdjustWindowRectEx`) in `PluginWindow::open` and `resize_native_window`, and drained a bounded batch of `WM_TIMER` messages during `service_platform_events` to prevent timer starvation under continuous host repaint.
- **Discovery & `moduleinfo.json` hardening** ([#30], [#52], [#53]):
  - Treated empty or ASCII-whitespace-only `moduleinfo.json` as absent (falling back to factory discovery).
  - Dropped invalid optional `Compatibility` entries with warning diagnostics while keeping core factory/`Classes` validation strict and bounded.
  - Made Windows/Linux bundle binary selection deterministic and added bounded Windows PE ABI inspection (`x86`, `x64`, `ARM64`, `ARM64EC`, `ARM64X`).
- **Test helper `ETXTBSY` hardening** ([#54]):
  - Synchronized fake helper/probe executable script creation in unit and integration tests behind explicit write/serialization guards.

## [0.12.0] - 2026-12-10

Fixes and additions ported from community forks, reviewed and adapted to the current code. Thanks
to [jasonstaczek], [TY17-write], [pchdev] and [Rodvader8], whose commits keep their authorship in the
history.

### Fixed

- The main audio and event buses start active even without `kDefaultActive`. IK Multimedia's TR5
  effects report their main buses with `flags == 0`, so both stayed inactive and the plugin
  received null channel pointers. The first `kMain` bus of each media type and direction is now
  activated at load and on `restartComponent(kIoChanged)`; aux buses still follow
  `kDefaultActive`. A main bus the plugin refuses at load stays inactive instead of failing the
  load. (contributed by [TY17-write] and [jasonstaczek])
- An inactive bus's channels point at a block-sized scratch buffer instead of null. HALion 7
  declares 33 stereo outputs, 32 inactive, and clears each on its first `process`; a null
  address crashed the host. Amplitude Imposer from ndc Plugs, whose sidechain bus is inactive,
  segfaulted on its first block for the same reason ([#25], reported by [mikerodd]).
  (contributed by [jasonstaczek])
- Editors whose size is only known after the view is attached open at the right size.
  `PluginWindow::open` builds the editor view once, not twice, and fits the window to the
  attached view. (contributed by [TY17-write] and [jasonstaczek])
- The X11 editor window is mapped after it is fitted to the editor, so it first shows at the
  editor's size. (contributed by [jasonstaczek])
- `Plugin::reserve_output_parameters` preallocates the output parameter pool off the audio
  thread and stops it growing; entries past it are refused and counted in
  `Plugin::output_parameter_refusals`. (contributed by [jasonstaczek])
- `Plugin::capture_parameter_edits` and `drain_heard_parameter_edits` hand the editor's gestures
  to the audio thread at the block that heard them. (contributed by [jasonstaczek])
- CI actions are pinned to commit SHAs. (contributed by [Rodvader8])
- A latency or IO restart taken through `ControlLink::take_restart_flags` is applied by the next
  `Plugin::service_host_requests`. That call found no flag of its own and returned early, so
  `latency_samples()` stayed stale and the buses were never reconfigured. Each flag is still
  reported once, by whichever took it.
- `Plugin::get_units` takes the stale mark a control link's drain or restart leaves on the unit
  list, so it queries the plugin's program names and attributes once per mark, not on every
  call until another control-thread call took the mark.
- A `CacheRebuild` or `BuiltCaches` dropped before it is installed, by an early return or a
  failed `try_lock`, marks its tables stale again, so the next `take_cache_rebuild` rebuilds
  them. Its marks were lost with it, and MIDI was routed by the old MIDI-mapping and
  program-change tables until a restart marked them again.
- On macOS, `PluginWindow::open` sizes the window to the size the editor's view reports before
  attaching it, when the view reports one, and still fits it again once attached. JUCE 6.0 and
  older position their view from the container's height at attach time, and landed offset when
  the container then shrank from the 800×600 placeholder.

### Added

- `ControlLink` (`Plugin::control_link`): a control-thread handle that services the plugin
  without the `Plugin` lock the audio thread holds.
  - `take_host_notifications` drains the plugin's `setDirty`, group-edit and `IProgress` requests,
    so they are no longer refused with `kResultFalse` when the host rarely takes the lock. The
    drain swaps the queue for a preallocated spare, so a push from `process` never reallocates.
  - `take_restart_flags` and `take_cache_rebuild` take `restartComponent` flags and the stale
    controller-derived tables. `Plugin::defer_cache_rebuilds`, `take_cache_rebuild` and
    `install_caches` (with `CacheRebuild`, `BuiltCaches`, `ReplacedCaches`) rebuild the MIDI
    mapping and program-change tables without the lock.
  - `has_editor`, `open_editor`, `close_editor`, `editor_size`, `take_editor_resize_request`
    and `set_editor_scale_factor`; `PluginWindow::with_link` runs an editor window through the
    link (on Windows, `open` still takes the `Plugin` lock while it opens the editor).
    `save_vstpreset` writes a preset without the lock. (contributed by [jasonstaczek])
- `Plugin::program_change_parameter` resolves a unit to its program-change parameter and program
  count. (contributed by [jasonstaczek])
- `list_plugin_classes` lists a module's factory classes without instantiating any. `ClassInfo`
  carries the sub-categories, vendor and SDK version the factory declares. (contributed by
  [TY17-write])
- `Parameter::unit_id` is the `IUnitInfo` unit a parameter belongs to. (contributed by [pchdev])
- `PluginUnit` programs carry their `MusicalInstrument`, `MusicalStyle` and `MusicalCharacter`
  attributes (`PROGRAM_ATTRIBUTES`). (contributed by [jasonstaczek])
- `ControlLink::service_run_loop` drives the Linux `IRunLoop` timers and file descriptors an
  editor registered, as `Plugin::service_run_loop` does, so a host that runs its editor through
  the link no longer locks the `Plugin` every UI frame to keep a VSTGUI editor painting. It does
  nothing on other platforms.
- `Parameter` and `PluginUnit` implement `Default`: a continuous `0.0..=1.0` parameter of the
  root unit, and the root unit (parent `-1`).

### Compatibility

- `Parameter::unit_id`, `PluginUnit::program_attributes` and
  `ClassInfo::{sub_categories, vendor, sdk_version}` are new public fields. Code that builds
  these structs with struct literals must add the fields, or end the literal with
  `..Default::default()`. This release is therefore a minor one.

## [0.11.3] - 2026-12-09

### Fixed

- Plugins built on iPlug2 produce audio instead of silence. The host activates the
  default-active buses after it negotiates the default bus arrangements, at load and on
  `restartComponent(kIoChanged)`, and `Plugin::set_bus_arrangements` re-activates the active
  audio buses once the plugin accepts. iPlug2 rebuilds its bus list in `setBusArrangements`,
  which clears the activation done before it. ([#24], contributed by gyopiazza)
- A plugin that reports no `IProcessContextRequirements` flags gets the full transport context
  (tempo, time signature, musical and continuous position), the same as a plugin without the
  interface. The SDK base classes report no flags by default, and plugins that keep that
  default may still read `ProcessContext::tempo`: FBDelay looped forever in `process` on a
  tempo of 0 with "Delay Sync to Host" on. A non-zero mask is honored as before. ([#24],
  contributed by gyopiazza)
- Spawning the isolation helper or the discovery probe waits out a transient "text file busy"
  (`ETXTBSY`) on Linux instead of failing. A binary that was only just written could not be
  executed while a concurrently forked process still held its write descriptor.

## [0.11.2] - 2026-12-01

### Fixed

- A bundle whose `moduleinfo.json` lists one old class id under two classes loads. Such an
  ambiguous old id is removed from every entry with a warning, so it resolves to no class;
  the bundle's other mappings and its own classes are unaffected. An old id listed twice for
  the same class is kept once. Before, either case failed the whole module, which made every
  plugin in the LSP Plugins bundle unloadable. ([#18], reported by AriGr-GIT; first
  non-fatal handling contributed by mikerodd in [#21])
- Component↔controller messages a plugin sends from another thread are delivered instead of
  dropped. The proxy copies each one (id and attributes) into a queue of up to 256 per
  direction, and `Plugin::service_host_requests` delivers the queue on the control thread
  before it reads restart flags. LSP Plugins reports its latency this way, so
  `latency_samples()` now changes from 0 to the plugin's real latency. A message the plugin
  implemented itself cannot be copied and is still dropped and counted. ([#19], reported by
  AriGr-GIT)

### Changed

- `libloading` is a dependency only off macOS; the macOS loader goes through CFBundle and
  never used it.

## [0.11.1] - 2026-11-08

### Fixed

- Linux/X11 standalone editor windows advertise and handle `WM_DELETE_WINDOW`, so
  closing the title bar lets the host detach the plugin before destroying its parent
  window. This prevents fatal X11 errors when an editor repaints during closure.
  `PluginWindow::closed_by_user` and `is_open` detect the request without taking the
  plugin mutex. Regression coverage verifies native close delivery and teardown order.
  ([#17], reported by MetalMan1245)

## [0.11.0] - 2026-11-04

### Added

- `Plugin::reserve_sysex` and `Plugin::send_sysex_from_slice_at`: SysEx can be sent from the
  audio thread with no allocation or free. `reserve_sysex` reserves buffers before processing
  starts (calls add up, so a few large buffers can sit beside many small ones),
  `send_sysex_from_slice_at` copies a message into the smallest free reserved buffer, and
  `process_audio` hands each buffer back to the reserve instead of freeing it. `send_sysex` is
  unchanged and still allocates; across process isolation the slice path sends an owned copy.
  ([#14] by jasonstaczek)

### Fixed

- The audio thread no longer waits on a plugin editor's `performEdit`. `process` drained the
  editor's edits under a blocking lock that `performEdit` takes on the editor's thread. It now
  uses `try_lock`; a held lock leaves the edits for the next block, so none is lost. ([#14])
- Plugins whose compatibility metadata is broken load again: a factory whose
  `IPluginCompatibility::getCompatibilityJSON` fails (Kontakt 8 returns `kResultFalse`) loads
  without old-class-id mappings, and a mapping to a class the module does not export (Spitfire's
  BBC Symphony Orchestra) is skipped with a warning instead of failing the whole module. The
  skipped mapping's old ids are still validated. ([#16] by gijzelaerr)

## [0.10.0] - 2026-10-09

### Added

- MIDI controller assignment queries, one-to-many `IMidiMapping2` controller mappings, live MIDI
  learning, and keyswitch/articulation metadata. Live input can be delivered through
  `Plugin::send_live_midi_event`, `AudioHandle::send_live_midi`, and `MidiSink::send_live_midi`;
  service deferred learning with `service_host_requests` on the control thread.
- `TransportPosition` and explicit transport seeking through `Plugin`, `AudioHandle`, and
  `RtControl`. Timeline playback now synchronizes the plugin's tempo and project position.
- `Plugin::is_editor_open`, `attached_editor_size`, and `attached_editor_can_resize` query an
  existing editor without creating a temporary view. These queries describe in-process views.
- Bus activation requests are exposed as `HostNotification::BusActivationRequested`, leaving
  the host in control of whether to change routing.

### Fixed

- Multi-architecture VST3 bundles select binaries compatible with the host process. Windows
  on Arm supports the appropriate Arm64EC/Arm64X fallbacks; incompatible bundles report a
  clear load error naming the process architecture and searched folders.
- Linux `ModuleEntry` receives the shared-library handle required by the VST3 ABI.
- Windows builds normalize VST3 enum constants to the unsigned field types they populate.
  Isolation helpers and discovery probes are located using their `.exe` filenames.
- MIDI program changes honor plugin controller mappings before falling back to program lists.
- Plugin setup and reconfiguration refresh cached latency/tail values; MIDI learning and
  transport context handling follow the controller and processor contracts more closely.
- CI metadata tests use a checked-in SDK-generated fixture instead of an installed Dexed
  plugin. Teardown tests still verify that destruction never occurs on the wrong thread,
  without leaking their own test allocations under LeakSanitizer.
- Updated `rtrb` to 0.3.5 and the workspace's `webbrowser` dependency to 1.2.2 to address
  RUSTSEC-2026-0274 and RUSTSEC-2026-0257. The published crate requires `rtrb >= 0.3.5`.

### Compatibility

- `HostNotification`, `process_isolation::HostCommand`, and `HostResponse` have new variants.
  Downstream exhaustive matches must handle them. Rebuild and deploy the isolation helper
  alongside the matching library version when using the new commands.
- Bundles without a compatible Windows/Linux binary now return `Error::PluginLoadFailed`
  instead of resolving another architecture's binary or attempting to load a directory.
- The library's default-feature MSRV remains Rust 1.85. The optional `egui-widgets` feature
  still requires Rust 1.92 or newer.

## [0.9.0] - 2026-07-28

### Changed (VST3 spec-compliance pass — behavior, some breaking)

A pass over the whole host against the VST3 3.7 specification: every place the library
guessed at a contract, sent a plugin something the spec forbids, or claimed a capability it
did not have. Most of it is invisible — plugins simply behave correctly now. These are the
parts that are visible from your code.

- **MIDI CC, pitch bend and channel aftertouch are now parameter changes, not events
  (breaking).** VST3 has no MIDI controller event: a plugin declares through `IMidiMapping`
  which of *its own* parameters each controller drives. `send_midi_cc`,
  `MidiEvent::PitchBend` and `MidiEvent::ChannelAftertouch` are looked up in that table and
  queued as sample-accurate parameter automation. **A controller the plugin does not map is
  now dropped** — silently, still returning `Ok(())` — because the previous code put
  `kLegacyMIDICCOutEvent` entries on the component's *input* event list, which the spec
  forbids; well-behaved plugins ignored them and the rest could misbehave. Plugins that
  implement `IMidiMapping` (most do) respond correctly for the first time; plugins that don't
  no longer receive controllers at all. Call `Plugin::midi_cc_to_parameter` first if you need
  to know. Poly aftertouch is unaffected — it is a first-class VST3 event. `midi_panic` now
  sends real note-offs for every tracked sounding note before routing CC 123/120/121 the same
  way, so it works on plugins that map no controllers.
- **`MidiEvent::ProgramChange` is a no-op on plugins without a program list (breaking).** It
  used to return `Err`. Program changes are resolved through a cache built at load, so the
  audio thread no longer scans `IUnitInfo` per event.
- **`save_state` returns a different byte format (breaking on downgrade).** VST3 defines two
  independent state streams and the library only ever saved one, so a restored plugin's
  editor could disagree with its sound. The blob is now a versioned envelope
  (`VST3HOST_STATE` magic, version, two lengths) carrying the component *and* controller
  streams. Still opaque, still `Vec<u8>`; **blobs written by older versions still load**
  (anything without the magic is treated as a bare component stream). Blobs written now are
  not readable by older versions. `save_vstpreset` gained the matching `"Cont"` chunk
  alongside `"Comp"`.
- **Sidechain and aux buses no longer start active (breaking).** Bus activation at load now
  honours `kDefaultActive` instead of switching every bus on. Secondary buses conventionally
  omit that flag, so a sidechain input that used to receive audio now needs an explicit
  `Plugin::set_bus_active`. An `activateBus` failure is a load error rather than a logged
  warning.
- **Windows class-id spelling fixed (breaking on Windows).** VST3 stores the first three GUID
  fields in COM byte order on Windows; the library hex-encoded them in memory order, so
  `PluginInfo::uid` was a byte-swapped non-canonical id there. It is now canonical on every
  platform. The old spelling is still accepted when *matching* (preset class ids,
  `load_plugin_class`), so existing presets load — but a Windows session keyed on the old uid
  string will not compare equal.
- **`get_parameter_changes` also reports processor-emitted automation.** `ProcessData`'s
  `outputParameterChanges` were wired up but never read, so a plugin's own automation output
  (LFOs, envelope followers, mapped CCs) was discarded. It is now drained into the same poll,
  merged with editor edits rather than short-circuited by them, and marshalled across process
  isolation (where the call previously always returned an empty `Vec`).
- **Stepped parameters quantize per spec (breaking, silent).** `Parameter::step_index` /
  `normalized_to_plain` truncate over `step_count + 1` buckets, as VST3 defines, instead of
  rounding over `step_count`. Same inputs, different plain values on stepped parameters.
- **`RtControl` and `AudioHandle` parameter changes no longer call the controller from the
  audio callback.** `setParamNormalized` belongs to the main-thread domain; the audio path now
  queues processor automation only, and the controller catches up from a bounded deferred-sync
  queue the next time a control-thread call runs. A parameter set from the audio side reaches
  the DSP immediately, the editor on the next control-thread touch.
- **`DetailedPluginInfo` gained `module_info` and `compatibility` (breaking for struct
  literals).** JSON round-trips are unaffected (both fields are `serde(default)`).
- **Editor resize follows the spec callstack.** `IPlugFrame::resizeView` now calls
  `IPlugView::onSize` back from inside the same call, as VST3 requires, and validates the
  view pointer and rectangle instead of just acknowledging. `PluginWindow::is_open` /
  `closed_by_user` may now enter plugin code (they service pending platform events);
  `EmbeddedEditor` is `!Sync` because it caches the last negotiated size.
- **Embedding a Wayland surface fails with an actionable error** naming the missing
  `IWaylandHost`/`IWaylandFrame` support, instead of "expected an X11 handle".
- **A preset load no longer claims to be a project load (breaking, silent).** VST3 lets a
  plugin ask where the bytes it is being handed came from — the host attaches an
  `IStreamAttributes` list to the `setState` stream and the plugin reads
  `PresetAttributes::kStateType` off it (the SDK ships `Vst::Helpers::isProjectState()` for
  exactly this). Every restore used to be tagged `StateType::kProject`, so a plugin could not
  tell a `.vstpreset` load from a session restore and no source path was ever provided. Now:
  `Plugin::load_state` still means a project restore (`kProject`, unchanged), while
  `load_vstpreset` and `load_preset` tag the stream `StateType::kTrackPreset` and publish the
  file's full path under `PresetAttributes::kFilePathStringType` (with the file's stem as
  `IStreamAttributes::getFileName`). `kTrackPreset` is the choice because `kProject` *is* the
  project case and `kDefault` is narrower than it reads — the SDK defines it as "restored from
  a preset (marked as *default*) or the host wants to store a default state of the plug-in" —
  so only `kTrackPreset` says "a preset file the user picked" without lying. A plugin that
  restores differently for a preset than for a session will now do so. New public
  `vst3_host::plugin::StateContext` and `Plugin::load_state_with_context` for hosts holding
  preset bytes they loaded some other way; the context crosses process isolation, so an
  isolated plugin's `setState` sees identical attributes. The isolation wire is skew-safe in
  both directions — the new `LoadState` field is `serde(default)`, and a helper that predates
  it ignores what it does not know and does the project restore it always did.

### Added (VST3 spec-compliance pass)

- **64-bit processing as a fallback.** The host negotiates `canProcessSampleSize` at load,
  prefers `kSample32`, and drives the plugin in `kSample64` when it refuses 32-bit. Your
  buffers stay `f32`; a plugin supporting neither now fails to load instead of being set up
  wrong.
- **`IComponentHandler2` tells the plugin the truth, and you can see what it asked for.**
  `setDirty` / `requestOpenEditor` / `startGroupEdit` / `finishGroupEdit` used to return
  "done" and discard the request. They are now queued and drained by
  `Plugin::take_host_notifications`, joined there by `IUnitHandler`/`IUnitHandler2` (unit
  selection, program-list changes), `IComponentHandler3` context menus (with
  `execute_context_menu_item` / `dismiss_context_menu`) and `IProgress` reports. **Drain it
  regularly**: the queue caps at 1024 and a full queue is refused back to the plugin with
  `kResultFalse`. Note that this stream and `take_parameter_edits` are ordered only within
  themselves — the group-edit brackets cannot yet be matched to the edits they enclose.
- **Restart flags are readable and actionable.** `Plugin::take_restart_flags` gained
  accessors for the remaining `kRestartFlags` (`midi_cc_assignment_changed`,
  `note_expression_changed`, `io_titles_changed`, `prefetchable_support_changed`,
  `routing_info_changed`, `keyswitch_changed`, `param_id_mapping_changed`), and the new
  `Plugin::service_host_requests` performs the deactivate/re-setup/reactivate dance a latency
  or I/O change requires. Both marshal across process isolation, where restart flags
  previously always came back empty.
- **`moduleinfo.json`, snapshots and class compatibility.** `discovery::read_module_info`
  parses a module's declared metadata (bounded and validated before anything is loaded),
  `discovery::get_plugin_compatibility` falls back to the factory's `IPluginCompatibility`
  class, and `discovery::discover_plugin_snapshots` lists the standard UI snapshot PNGs by
  reading directory metadata only. `Plugin::class_compatibility` / `replaced_class_ids` expose
  the retired class ids a plugin supersedes, and `Vst3Host::load_plugin_class` loads a
  specific class from a multi-class factory. These live in `vst3_host::discovery`; they are
  not re-exported at the crate root.
- **`IPluginFactory3`.** The host context is passed to the factory, and class metadata is read
  as UTF-16 where available, so non-ASCII names and versions are no longer mangled.
- **New plugin interfaces the host now speaks:** `IEditControllerHostEditing`
  (`begin_host_edit` / `end_host_edit`), `IMidiLearn` (`send_midi_learn`), `IAutomationState`
  (`set_automation_state`), `IRemapParamID` (`remap_parameter_id`, for loading a project saved
  with an older version of a plugin), `IProgramListData` / `IUnitData` (`get_program_data` /
  `set_program_data` / `get_unit_data` / `set_unit_data`), `IUnitInfo` unit selection
  (`selected_unit` / `select_unit`, `program_pitch_names`), `IStreamAttributes` (host state
  streams now declare their `StateType`), and `IDataExchange` — a bounded host-side queue with
  `Plugin::take_data_exchange_blocks` for plugins that stream analysis data to their editor.
  `IPlugInterfaceSupport` advertises exactly these, and no longer claims host-side interfaces
  it has no business offering.
- **Editor sizing and scaling.** `Plugin::editor_can_resize` / `resize_editor` negotiate a
  size through `checkSizeConstraint` + `onSize` and return what the plugin accepted;
  `Plugin::set_editor_scale_factor` offers a content scale through
  `IPlugViewContentScaleSupport`. On Windows `PluginWindow` applies the window's DPI
  automatically at open and on `WM_DPICHANGED` (serviced by the new
  `PluginWindow::service_platform_events`). `EmbeddedEditor::try_set_rect` reports the
  negotiated rectangle and `take_resize_request` surfaces plugin-initiated resizes.
- **Full VST3 event I/O.** `PluginEvent` / `PluginEventData` carry every event type the spec
  defines — including SysEx (`Plugin::send_sysex`, `send_sysex_at`), note expression text,
  chord and scale events — in both directions (`take_output_events`, plus the lock-free
  `output_event_handle`). `MidiEvent` remains the convenience layer over it.
- **Per-bus audio.** `Plugin::audio_bus_layout`, `create_bus_audio_buffers` and
  `process_bus_audio` let a host address a plugin's individual buses (sidechain in, multi-out)
  instead of one flattened channel list.
- `RtControl::service_teardown` — see the fix below.

### Fixed (VST3 spec-compliance pass)

- **A zero-sample flush handed the plugin audio buses it must not see.** VST3's parameter-only
  `process()` call requires no bus counts and no channel pointers; both are now cleared for
  that call and restored afterwards, including when the plugin reports failure.
- **Bus arrangements were never negotiated.** The plugin's own advertised arrangements are now
  fed back through `setBusArrangements` before the first `setupProcessing`, and again when it
  raises an I/O restart, so a plugin that only finalizes its layout on that call is configured
  rather than assumed.
- **Component↔controller messages from the wrong thread vanished without trace.** VST3
  requires `IConnectionPoint::notify` on the UI thread and the host's proxy drops anything
  else, exactly as the SDK reference host does — but silently. The drops are now counted and
  logged (first occurrence, then every 256th, plus a total when the plugin unloads), so a
  plugin whose meters never update is diagnosable. The "UI thread" is the thread that loaded
  the plugin; see [the threading model](docs/explanation/threading.md).
- **The discovery host context could dangle during module unload.** `IPluginFactory3` stores
  the `setHostContext` pointer in a module global without retaining it, and the host
  application was declared after the module in all three discovery paths — so it dropped
  first, leaving that global pointing at freed memory for the rest of teardown. It now
  outlives the factory and the module.
- **A dead isolation helper looked like "nothing to report".** The polling accessors
  (`get_parameter_changes`, `take_parameter_edits`, `take_host_notifications`,
  `take_data_exchange_blocks`, `take_restart_flags`, `latency_samples`, `tail_samples`,
  `midi_cc_to_parameter`) turned a transport failure into an empty result. They still return
  the same types, but now log the failure once per death; the crash itself continues to
  surface from the next fallible command.
- **`RealtimePluginRunner` could destroy a plugin on the audio thread.** Teardown is handed to
  the thread that created the runner over a one-slot channel and serviced by
  `RtControl::service_teardown`; a full or disconnected channel leaks rather than running COM
  termination and unloading executable code from a real-time callback.
- **An isolated load that killed the helper is retried once with a fresh helper.** Some real
  plugins lose a race inside their own cold-start initialization and take the process down
  with them: Dexed (JUCE) segfaults or aborts in `juce::MessageQueue::runLoopSourceCallback`,
  dispatching an async update into an object whose construction has not finished, on ~6% of
  cold loads in a fresh helper (measured 13 failures in 200 loads). Nothing the host does
  provokes or prevents it. A helper that dies *during* `LoadPlugin` held nothing worth keeping
  — its load never completed — so the load is now replayed once against a freshly spawned
  helper (250 ms backoff, `log::warn!` with the crash detail). This covers the initial
  isolated load, `Vst3Host::probe_plugin`, `Plugin::recover()` and the auto-recover respawn
  alike, and it is bounded at one retry so a plugin that genuinely cannot load still errors
  after two attempts. Only `LoadPlugin` is replayed — every other command runs against a
  helper holding live plugin state a fresh process would not have. Separately, an auto-recover
  attempt whose respawn+reload failed used to abandon the command outright; it now spends one
  of `auto_recover_max_retries` and tries again, which is what that budget always claimed to
  mean.

### Fixed (third pass — five parallel subsystem reviews)

Five reviewers went over the whole workspace — COM internals, the realtime path, process
isolation, the public surface, the inspector — and every confirmed finding was fixed and
regression-tested (four new test files, ~50 findings). Highlights:

- **Plugin stdout could permanently desync the isolation protocol.** The helper's protocol
  channel was fd 1, shared with the plugin it hosts; one `printf` line and every later
  command received the *previous* command's reply — silently. The helper now claims a
  private fd for the protocol and points fd 1 at stderr before any plugin code runs.
  Relatedly, NaN/Inf samples no longer break the Process exchange: audio crosses the wire
  as base64 bit patterns instead of JSON numbers (which encode non-finite as `null`).
- **The VST3 lifecycle order was wrong on the primary path**: `setActive` ran before any
  `setupProcessing`, so a plugin that sizes its DSP during activation prepared at its
  default rate. Measured on Dexed at 96 kHz: envelope timing was 48% off, now 1.2%. Setup
  now runs first, and a changed configuration deactivates before re-running setup, as the
  spec requires and `reconfigure` already enforced.
- **`IComponent::initialize` failures were ignored**, and error unwind after a successful
  init released COM objects without `terminate()` before unloading the bundle — a plugin
  thread started in init could be executing unmapped code. Both fixed; teardown is a scope
  guard sharing its implementation with `Drop`.
- **The duplex input bridge dropped samples, not frames, on ring overflow** — one overflow
  left stereo permanently L/R-swapped. Push/pop are now frame-atomic and the ring capacity
  is always a whole number of frames.
- **A probed plugin's grandchild could hang `discover_plugins_safe` forever** (and
  `Plugin::drop`, via the same unbounded pipe-reader join in the isolation supervisor):
  the pipe only hits EOF when *every* write end closes, and license-daemon-style children
  inherit it. All waits are bounded now; readers detach instead of joining.
- **Split blocks fired every queued event in chunk 0** with clamped offsets — up to ~20 ms
  early, collapsing relative timing between events. Events and parameter changes now land
  in the chunk containing their offset, rebased.
- **`MemoryStream` could be panicked across the FFI boundary** (process abort) by a huge
  seek followed by a write; now checked arithmetic against a 64 MiB cap with proper COM
  error codes instead of unwinding out of an `extern "system"` thunk.
- Isolation robustness: a helper crash mid-response is classified as `PluginCrashed`
  immediately (was `Error::Other` for one command cycle); recovery replays live transport
  (tempo, time signature, playing) instead of load-time values; load/save-state commands
  get their own 30 s deadline and a timeout on them is not auto-retried into a
  helper-killing loop; all helper output is bounded and wire-provided counts clamped.
- Panics and contract gaps reachable from safe code: `render_to_wav(f64::INFINITY)`
  capacity-overflow panic; unvalidated `MidiEvent` fields reaching plugins as out-of-spec
  values (pitch 255, velocity 2.0, negative CC bytes); `points_for_block` offsets wrapping
  past `i32::MAX`; `note_to_name` fabricating names for 128–255 that `name_to_note`
  rejects; the builder accepting time signatures the runtime rejects;
  `process_audio`-while-stopped allocating a String per block on the audio thread instead
  of returning `Error::NotProcessing`; unbounded `pending_param_changes` growth while
  stopped; and audio-callback command drains with no iteration cap.
- `restartComponent` flags are recorded and exposed (`Plugin::take_restart_flags`) instead
  of acknowledged and dropped; multi-class factories report the class actually
  instantiated, not the first audio class; macOS bundle loading honors
  `CFBundleExecutable` before falling back to scanning `Contents/MacOS`.

### Changed (breaking — lands in the next release)

- `WindowHandle::from_nsview` / `from_hwnd` are now `unsafe fn`: they grant exactly the
  capability `from_raw` guards, and a safe caller could previously make the plugin
  dereference a garbage pointer. `from_x11` remains safe (X11 ids are integers).
- `AudioHandle` / `RtAudioHandle` are now genuinely `!Send`, as their docs always claimed:
  the `unsafe impl Send` on the cpal stream wrapper is gone (`AudioStream` and
  `AudioBackend::Stream` dropped their `Send` bounds). `MidiSink`, `RtControl` and
  `RealtimePluginRunner` remain `Send`.
- The isolation wire format changed (base64 audio, tagged non-finite floats): the
  `vst3-host-helper` binary must come from the same build as the library (`just helper`).
  A hosted plugin's stdout now appears on the host's stderr.
- `SafeDiscoveryReport` gained a public `error` field (plus `scan_ran()`), so a scan that
  could not run is distinguishable from "no plugins installed".
- `Vst3HostBuilder::build()` rejects time signatures the runtime rejects (denominator not
  in 1|2|4|8|16); previously they were accepted and advertised to every plugin.

### vst3-inspector

- Loading a plugin resets per-plugin UI state: automation detaches from its parameter id
  (it previously kept writing the old id into the newly loaded plugin at ~60 fps), the
  stale edit highlight clears, and held virtual-keyboard keys are released.
- A failed load can be retried — a plugin is only "Current" once its load succeeded — and
  the session file remembers the loaded path, not the last attempt.
- The headless selftest fails on silence instead of printing `SELFTEST OK` regardless.
- MIDI handling: file playback resyncs its clock after a UI stall instead of flushing the
  backlog through the command ring (dropped NoteOffs no longer leave notes stuck), MIDI
  input connects by port name so device hotplug can't bind the wrong port, file-player
  events show up in the MIDI Monitor, and plugin channel aftertouch is labeled correctly.
- The native editor window's close button is detected (macOS visibility probe; Windows
  handles `WM_CLOSE` itself instead of letting the HWND die under a live `IPlugView`) and
  the GUI state resyncs; file dialogs run async so they no longer freeze the plugin
  editor's run loop.

### Fixed (second review pass)

Three more reviewers went at the crate — one debugging a real crash, one attacking the changes
above, one running adversarial inputs through the public API. Everything below was reproduced.

- **Four regressions from the fixes below, before they ever shipped in a release.** The chunked
  `process()` panicked on the audio thread when the caller's channel Vecs had unequal lengths (the
  block length comes from the first channel, so a shorter later channel got sliced past its end);
  it span forever if `block_size` was 0; gating the helper/probe ancestor search on
  `debug_assertions` broke every isolation test in release builds, because test binaries live in
  `target/<profile>/deps` where no other resolver looks; and the inspector's WAV-export toast was
  erased by the reload it triggers, so the export result was never visible at all.
- **`Vst3HostBuilder::build` validates sample rate and block size**, matching
  `Plugin::reconfigure`. The two disagreed: `block_size(0)` gave permanent silence and
  `sample_rate(0.0)` reached `setupProcessing`, where plugins computing `1.0 / sampleRate` produce
  NaN coefficients.
- **`RmsWindow` could be latched to silence permanently by one bad sample.** The running sum is an
  accumulator, so a NaN (or a sample large enough that its square overflows) poisoned it forever —
  evicting the entry subtracts NaN again — and `rms()`'s `max(0.0)` guard renders NaN as `0.0`. A
  meter would read digital silence for the rest of its life while full-scale audio flowed through.
  `RmsWindow::from_duration` also panicked with a capacity overflow on a non-finite duration.
- **A symlink loop made plugin scanning hang forever.** `scan_directory` recursed on `is_dir()`,
  which follows symlinks, with no visited set — so a plug-in folder containing a link to an
  ancestor wedged the scan while the result list grew unboundedly with textually distinct
  duplicates that `dedup` couldn't collapse. Directories are now tracked by canonical path.
- **Automation could stop audio rendering entirely.** Only the interpolating branch of
  `value_at_time` clamped, so a curve whose first or last point was out of range returned it raw to
  `Plugin::set_parameter_at`, which rejects it — and `Timeline::drive_block` propagates that
  *before* processing audio, so rendering stopped once the playhead reached the last point, losing
  that block's MIDI with it. All branches now clamp and map non-finite to a usable value.
- Overflow panics reachable from public APIs: `Timeline::advance_block` after a large
  `seek_frame`, `ParameterAutomation::points_for_block` with an absurd block length, and
  `midi::name_to_note` on an extreme octave (`"C2147483647"`).
- The inspector serviced the Linux editor run loop with a raw `try_lock`, which treats a poisoned
  mutex as a failed race — permanent, not transient — so a VSTGUI editor would stop painting for
  the rest of the session after any audio-thread panic.

### Changed

- `Vst3Host::discover_plugins` now documents that it instantiates every candidate **in-process**,
  so a plugin that aborts during its own init takes the host down with it — verified with a
  licensed Waves plugin that aborts with "Rust cannot catch foreign exceptions" during its license
  check. [`discover_plugins_safe`] exists for this and should be preferred.

### Fixed

Found by a five-lens review of the whole crate; each was confirmed by reading the code, and two
were reproduced standalone.

- **Dropping a `Plugin` with its editor open never detached the view.** Teardown deactivated and
  `terminate()`d the controller, then released the `IPlugView` as a plain field drop — so a view
  that was still `attached()` was destroyed without `removed()`, leaving the plugin's platform
  frame and idle timer pointing at a host window the caller was about to free. `open_editor` /
  `close_editor` paired correctly; the drop path didn't. It now detaches first.
- **A failed `process()` skipped every per-block cleanup.** The early return bypassed the input
  event clear, the input parameter queue clear *and* the pending-change clear (the comment claiming
  otherwise was wrong), so a plugin returning a failure code got every stale event re-delivered on
  each subsequent block — re-triggering held notes — while the queues grew without bound. Cleanup
  now always runs, and the error is a non-allocating `Error::ProcessFailed(tresult)` instead of a
  `format!` on the audio thread (`Error::NotProcessing` likewise).
- **`Plugin::note_off(NoteId)` sent pitch 0 on channel 1.** The event carried only the note id, so
  any synth that matches releases by pitch — most non-MPE synths — never released the real note.
  Note-ons are now tracked (bounded, pre-reserved, no audio-thread allocation) so the release
  reproduces the original channel and pitch.
- **A caller block larger than the configured block size left the tail silent.** The plugin may
  only be handed `maxSamplesPerBlock` at a time and the excess was simply dropped, which is
  reachable in practice: the cpal backend clamps the requested buffer size *up* into the device's
  supported range, and `BufferSize::Default` lets the device choose. That produced an audible gate
  at the device's block rate and a transport advancing at a fraction of real time. Oversized blocks
  are now split into successive chunks; queued events apply to the first chunk.
- **`midi::name_to_note` panicked on non-ASCII input.** It sliced at byte index 1 to detect a flat,
  which is not a char boundary once `to_uppercase` produces a multi-byte char — so `name_to_note("éB3")`
  panicked instead of returning `None`, from a safe `Option`-returning parser fed by text fields.
  Now parsed by chars.
- **Stepped-parameter helpers used the wrong `stepCount` convention.** VST3 counts the gaps between
  discrete values, so a toggle is `1` and an N-value list is `N-1` — the convention this crate
  already relies on in `select_program` and that `test-plugin` uses. But `is_boolean()` tested `== 2`
  and `is_discrete()` tested `> 1`, so a three-way selector was reported as a toggle (its third
  value unreachable through `format_value`) while a real bypass toggle was reported as continuous.
  `is_boolean()` is now `== 1`, `is_discrete()` is `>= 1`, `normalized_to_plain` snaps toggles too,
  and the new `Parameter::step_index` reports which of the `step_count + 1` values is selected.
- **The helper and probe lookup no longer executes binaries found above the executable in release
  builds.** Both resolvers walked up ancestor directories and ran any `target/{debug,release}/…`
  they found — a fine convenience in a cargo tree, an arbitrary-code-execution foothold in a shipped
  app, since the spawned binary is then trusted for everything the host believes about a plugin.
  The ancestor walk is now `debug_assertions`-only; release builds use the explicit path/env
  override or a binary beside the executable.

### Changed

- `Error` gained `ProcessFailed(i32)` and `NotProcessing`. The enum is `#[non_exhaustive]`, so
  matching code is unaffected, but text that used to arrive as `Error::Other` now has its own
  variants.

### vst3-inspector

- The plugin is now loaded on the UI thread. Only introspection runs on a worker — the library's own
  `docs/explanation/threading.md` requires `load_plugin` to run on the thread that will drive the
  GUI, warning that a plugin which builds its controller's resources elsewhere crashes when its
  editor is opened. The inspector was doing exactly that, and superseded loads were dropped (full
  COM teardown) on the worker thread too.
- WAV export no longer always claims the reload failed. It inferred success by checking `self.audio`
  immediately after starting a load that is asynchronous, so the check always saw `None`: users
  always got "reloading the live plugin failed" and never the real export result, and the state
  snapshot it meant to restore was silently discarded. The snapshot now rides along with the reload
  and is applied when it completes. Export also closes the editor window first, so the old instance
  is really gone before a second one loads.

## [0.8.0] - 2026-07-27

### Added

- **Linux `IRunLoop` host service, so VSTGUI-based plugin editors work.** The host frame
  (`HostPlugFrame`) now also implements `Steinberg::Linux::IRunLoop`: the plugin's editor
  registers its file-descriptor event handlers (its X11 connection) and periodic timers with
  the host, which are serviced by a new `Plugin::service_run_loop()` — call it on the UI
  thread every frame (~30–60 Hz) while an editor is open. Without this, VSTGUI-based editors
  (and most non-JUCE UIs) attach but never paint or respond; JUCE-based editors were
  unaffected because they drive their own event loop. Verified end-to-end against sfizz
  (VSTGUI): the editor paints, its knobs and file dialog respond, and audio renders. Timers
  and fd handlers are serviced snapshot-then-invoke so a callback can safely re-register from
  inside itself (VSTGUI does). No-op on non-Linux and under process isolation. Contributed by
  [@Rodvader8](https://github.com/Rodvader8) ([#10]).

### Fixed

- **`outputParameterChanges` is cleared before each process block.** The container is reused
  across blocks; without a reset, a plugin emitting output parameter changes for the same id
  every block kept being handed its own already-active queue and appending to it — mixing
  stale points into later blocks, making sample offsets describe more than the current block,
  and growing point storage without bound (so the audio thread could reallocate long after
  warm-up). The clear resets the active count only, so pooled queues keep their capacity and
  the reset stays allocation-free. Reported by [@Boscop](https://github.com/Boscop) ([#8],
  fixed in [#9]).
- The Linux run-loop registry is cleared in `close_editor`, so a plugin that doesn't
  unregister its own event handlers or timers can't leave the host dispatching into a removed
  view on the next `service_run_loop()`.
- **Host-side buffers a plugin fills are now all bounded.** A sweep for more of the
  unbounded-growth class [#8] reported found four more buffers with the same shape — written
  from the plugin side, drained only by an optional host poll. They now share the policy
  outgoing MIDI already used (`MAX_OUTPUT_MIDI`): pre-reserved to the cap so steady-state
  pushes never reallocate, and pushes past it dropped.
  - The `IComponentHandler` gesture log grew for the plugin's lifetime unless the host called
    `Plugin::take_parameter_edits()`, which is optional — dragging one knob appends per UI
    frame.
  - The raw `performEdit` sink grew the same way while the plugin wasn't processing.
  - The editor-parameter stash was appended **on the audio thread** every block and drained
    only by `Plugin::get_parameter_changes()`, which `RealtimePluginRunner` never calls — so
    the runner documented as allocation-free in steady state would grow and reallocate on the
    audio thread for as long as an editor stayed open.
  - `HostEventList` had no cap and `process()` (its only drain) returns early while stopped,
    so queueing MIDI at a stopped plugin grew without bound and then dumped every stale event
    into the first block once it started.
- Drains no longer `mem::take` their buffers, which left a zero-capacity `Vec` behind so the
  next push reallocated — the anti-pattern `HostEventList::for_each_then_clear` already
  documented avoiding.

### Known limitations

- Nothing drains editor feedback in the realtime path, so a `play_realtime` host sees no
  editor parameter changes (they are bounded and discarded rather than accumulating). Giving
  `RtAudioHandle` a parameter-feedback ring like `AudioHandle`'s is still to do.
- GUI across the process-isolation boundary is still not implemented, and
  `Plugin::service_run_loop()` is a no-op for isolated plugins.

## [0.7.0] - 2026-07-14

### Added

- **Full `PluginInternal` parity for process-isolated plugins.** Everything the in-process
  path supports now marshals across the IPC boundary:
  - `Plugin::reconfigure` and `Plugin::set_process_mode` (`kRealtime`/`kOffline`), so
    faster-than-real-time offline bouncing works out-of-process. Contributed by
    [@ro-ag](https://github.com/ro-ag) ([#7], fixes [#6]).
  - `bus_arrangements` / `set_bus_arrangements` (speaker-layout query and negotiation),
    `get_units` (unit/program-list enumeration — previously silently empty),
    `latency_samples` / `tail_samples` (previously silently `0`), and
    `midi_cc_to_parameter` (`IMidiMapping` — previously silently `None`).
- **Crash recovery replays the runtime config.** `Plugin::recover()` (and auto-recover)
  reloads a respawned helper at the last `reconfigure`d sample rate / block size and
  re-applies a non-default process mode, instead of silently reverting to the load-time
  settings. Verified end-to-end by a capstone that kills the helper and proves the rendered
  pitch is unchanged.
- MIDI input example (`examples/`).

### Fixed

- The isolation helper sized `process` output buffers as *bus count × 2* (a stereo-per-bus
  assumption), silently dropping channels beyond two per bus after a negotiated non-stereo
  arrangement; it now uses the plugin's live per-bus channel count.
- `Plugin::output_channel_count()` on an isolated plugin returned the load-time snapshot
  forever; a successful `set_bus_arrangements` now refreshes it from the arrangement the
  plugin actually applied.
- The helper committed its tracked sample rate before the plugin accepted a `Reconfigure`;
  a rejected reconfigure no longer desyncs the post-crash reload rate.
- `Plugin::reconfigure` rejects `block_size > i32::MAX` instead of silently truncating it in
  the internal casts.

## [0.6.1] - 2026-07-08

### Fixed

- **Memory leak: host-owned COM objects leaked a reference on every `process()` setup.** The
  host handed borrowed, host-owned COM objects to the plugin with `to_com_ptr().into_raw()`,
  which transfers a `+1` reference that is never released. The affected pointers — `ProcessData`
  input/output event lists and parameter changes, the `IComponentHandler` passed to
  `setComponentHandler`, and the `IParamValueQueue` pointers returned from `IParameterChanges` —
  are only borrowed for the duration of the call, so they are now passed as borrowed pointers via
  `as_com_ref().as_ptr()`. The `queryInterface` sites are unchanged: returning ownership there is
  required by the COM contract. LeakSanitizer reported 944 bytes leaked in 17 allocations before
  the fix; the sanitizer suite is clean after. ([#4])
- Bumped the `crossbeam-epoch` lockfile entry to 0.9.20 to clear an advisory flagged by
  `cargo-deny`.

## [0.6.0] - 2026-07-06

### Added

- **Timeline / sequencer engine** (`transport` module): schedule MIDI clips (`MidiClip`) and
  parameter-automation lanes (`AutomationLane`) on a beat grid and drive them into a plugin
  sample-accurately. `Timeline::advance_block` resolves the next block to `(event, sample_offset)`
  and `(param_id, sample_offset, value)` lists; `Timeline::drive_block` pushes them into a
  `Plugin` and renders one block. Beats timebase at a constant tempo (a tempo curve is future
  work). Exported from the crate root and prelude.
- `RtControl::send_midi_at`, `AudioHandle::send_midi_at`, `MidiSink::send_midi_at`, and
  `HostCommand::SendMidiAt` (isolation) carry a MIDI sample offset end-to-end, so scheduled notes
  land at the same block position on the in-process, lock-free, and isolated paths (the realtime
  and mutex playback bridges previously dropped the offset to block start).
- `Plugin::output_midi_handle()` returns an [`OutputMidiConsumer`] — a `Send` + `Sync` handle
  for draining the MIDI a plugin emits (arpeggiators, MPE, thru) from any thread without locking
  the audio thread. Pairs with `RealtimePluginRunner`: the lock-free runner previously had no way
  to surface output MIDI; now you take the handle, move the plugin into the runner, and poll from
  your UI thread while the audio thread pushes. In-process only (`None` under process isolation,
  where output MIDI crosses the boundary in IPC responses).
- **Android build support**: the crate now compiles for `target_os = "android"` (verified
  on-device on `arm64-v8a`, Android 13). Android reuses the Linux VST3 module path — `dlopen`
  plus the required `ModuleEntry`/`ModuleExit` entry points — so discover → load → parameters →
  `process_audio` all run natively on a phone through the library's public API. Plugin-editor
  windowing is not supported on Android (`PluginWindow::open` returns an error; there is no X11).

### Changed

- Output MIDI is now buffered in a lock-free bounded queue (`crossbeam-queue`) instead of an
  `Arc<Mutex<Vec>>`, so capturing emitted events takes no lock on the audio thread (oldest event
  dropped when full, as before).

- `RealtimePluginRunner::process` is now allocation-free and `Drop`-free in steady state — no
  per-block heap allocation, reallocation, or free once warmed up, even while parameter changes
  and MIDI (in and out) flow — given a fixed-size buffer and an in-process plugin. Fixed the
  three steady-state churns: `pending_param_changes` (drained in place instead of `mem::take`),
  the per-block `ParameterValueQueue` recreation (now a reuse pool), and output-MIDI capture
  (drained in place into a pre-reserved buffer). Guarded by `tests/alloc_tests.rs`. Not yet
  lock-free (a few short, uncontended mutexes remain per block); see the `RealtimePluginRunner`
  docs.

## [0.5.0] - 2026-06-23

### Added

- **Program selection** — `Plugin::select_program(unit_id, program_index)` selects a program
  from a unit's `IUnitInfo` program list (via the unit's `kIsProgramChange` parameter), and
  `MidiEvent::ProgramChange` is now honored instead of rejected (routed to the root unit's
  program-change parameter; the MIDI channel is ignored, as VST3 has no channel→unit mapping).
  Marshaled across process isolation.
- **Bus activation** — `Plugin::set_bus_active(media_type, direction, bus_index, active)` calls
  `IComponent::activateBus`, unlocking sidechain/aux/surround buses that must be explicitly
  activated. New public `audio::MediaType` and `audio::BusDirection` enums. Marshaled across
  process isolation.
- **Parameter-edit gesture capture** — `Plugin::take_parameter_edits()` drains an ordered log of
  the plugin GUI's `beginEdit`/`performEdit`/`endEdit` callbacks as `ParameterEdit` /
  `ParameterEditKind`, so hosts can record automation gestures, not just final values (which
  `get_parameter_changes` still returns). Marshaled across process isolation.
- **Runtime transport mutation** — `Plugin::set_tempo`/`set_time_signature`/`set_playing` change
  the `ProcessContext` transport on the next block while processing. Lock-free equivalents on
  `AudioHandle` and `RtControl` apply the change from the audio callback without a lock.
  Marshaled across process isolation.
- **Live MIDI input** (feature `midi-input`) — `midi_input::list_midi_input_ports`, `connect`,
  and `bind_to_handle` bind a hardware/virtual MIDI port (via `midir`) and forward parsed events
  into a running `AudioHandle`. New `AudioHandle::midi_sink()` returns a `Send` `MidiSink` for
  cross-thread MIDI injection. Off by default; additive when disabled.
- Export `AutomationCurve` and `AutomationPoint` from the crate root and prelude — they were
  public but unreachable without the full module path, even though `ParameterAutomation::with_curve`
  takes an `AutomationCurve`.

### Documentation

- Synced the user docs with 0.4.x: documented the crash-resistant discovery API
  (`discover_plugins_safe`, `SafeDiscoveryReport`, `probe_timeout`, the `vst3-host-probe`
  binary), corrected stale "MPE is in-process only" claims (it now works across process
  isolation), and fixed the "no GUI across the boundary" note (macOS isolated editors work).

## [0.4.2] - 2026-06-23

### Changed

- Inspector loads plugins on a background thread: introspection, load, and audio start run off
  the UI thread, so a slow or hanging plugin (e.g. Reason Rack) no longer freezes the window —
  it shows a "Loading…" spinner and stays responsive. (A crashing plugin still aborts the
  process; only process isolation contains crashes.)
- Documented and test-locked the process-isolation hang guarantee: a plugin that hangs the
  helper (including during load) yields a timeout error and the helper is killed, so it can't
  block the host. A plain in-process `load_plugin` is synchronous and cannot be bounded — a
  hanging plugin (e.g. Reason Rack, which expects its host ecosystem) blocks the caller, so
  load it with process isolation.

## [0.4.1] - 2026-06-23

### Fixed

- Restore the `IPluginBase::terminate()` teardown that 0.4.0 dropped. 0.4.0 skipped `terminate()`
  to work around a crash in Waves/WaveShell's own `terminate()`, but that regressed plugins
  which **require** it to break their controller↔component link before release — e.g. Jup-8000
  and Analog Lab V crashed on unload. `terminate()` is the spec-compliant teardown and is needed
  by most (especially dual-component) plugins, so it is called again. WaveShell loads and runs
  but can crash intermittently on unload (a Waves packaging bug); use process isolation if a
  clean unload matters for such plugins.

## [0.4.0] - 2026-06-23

### Added

- **Crash-resistant plugin discovery**: `Vst3Host::discover_plugins_safe()` (and
  `discovery::discover_plugins_safe` / `probe_plugin_info_isolated`) introspect each plugin in
  a throwaway `vst3-host-probe` subprocess, so a plugin that `abort()`s or makes a
  pure-virtual call during instantiation is skipped (reported in `SafeDiscoveryReport.skipped`)
  instead of taking down the host. `Vst3HostBuilder::probe_timeout` bounds each probe. The fast
  in-process `discover_plugins` is unchanged. (Trades scan speed for safety — one process per
  plugin.)
- **Per-note expression (MPE) across process isolation**: `note_on` / `note_off` /
  `send_note_expression` / `note_expressions` now marshal to the isolation helper, so MPE works
  the same in-process and out-of-process (previously the isolated path returned "not
  supported"). Verified end-to-end: a Tuning expression bends a voice an octave across the
  subprocess boundary.

### Removed

- `Vst3HostBuilder::auto_isolate_problematic` and the internal name-based "Objective-C
  conflict" detection. They auto-isolated plugins like Waves/WaveShell out-of-process by
  matching their filename — a band-aid for a crash that is now fixed properly (see below), so
  those plugins load in-process like any other. Explicit `with_process_isolation(true)` is
  unchanged for callers who still want isolation. The hardcoded Ozone discovery blacklist was
  also removed (Ozone loads fine).

### Fixed

- Plugins that crash in their own `terminate()` no longer take down the host. Some plugins —
  notably shell plugins like Waves' WaveShell — null-deref inside `terminate()` on teardown
  (an uncatchable native crash). `Plugin` teardown now stops processing, deactivates, and
  disconnects the component/controller, then drops the COM references (the plugin frees itself
  in its destructor via `Release`) — it no longer calls `terminate()`. Real hosts mitigate the
  same way. WaveShell, Ozone Imager, and Access Virus Editor now load and tear down cleanly
  in-process.
- Loading **or opening the editor of** an editor-style plugin no longer crashes the host.
  Three places created the plugin's editor view to probe it (the `has_gui` check at load,
  `has_editor()`, and `get_editor_size()` — the latter run by `PluginWindow::open()` before
  attaching) and then called `IPlugView::removed()` on the view. But those views were never
  `attached()`, which violates the `IPlugView` lifecycle. Plugins that only initialize their
  close state on attach (e.g. Access Virus Editor) segfaulted in `OnUIClose()`. The probe views
  are now released (dropped) without the spurious `removed()` call; only the real
  attach/detach path (`open_editor`/`close_editor`) calls `removed()`.

## [0.3.0] - 2026-06-22

### Added

- **Per-note expression (MPE)**: `Plugin::note_on` returns a `NoteId`, and
  `send_note_expression(id, NoteExpressionType, value)` targets per-voice expression
  (tuning / volume / pan / brightness / …) via VST3 note-expression events;
  `note_expressions()` discovers what a plugin supports (`INoteExpressionController`). Verified
  end-to-end against a new in-repo `test-plugin/` VST3 synth (`just test-plugin`) — a Tuning
  expression bends one voice an octave.
- `AudioHandle::try_lock` — non-blocking plugin lock for UI/render threads. Returns `None`
  when the audio callback holds the lock (held for each `process_audio` block) instead of
  stalling the caller.
- **Lock-free side channels on `AudioHandle`** so a UI/control thread never contends with the
  audio thread on the hot path: `send_midi` / `set_parameter` / `midi_panic` queue control onto
  a ring the callback drains before each block; `output_levels` (per-channel peak via atomics),
  `drain_output_midi`, and `drain_parameter_changes` read feedback the callback publishes after
  each block. The plugin mutex (`lock()`) is now only needed for rare state ops (preset
  save/load, WAV export, processing start/stop). `play`/`play_with_backend` wire this
  automatically.

### Changed

- Inspector: the Processing tab now scrolls instead of clipping content on a short window,
  secondary sections collapse, and the on-screen keyboard / VU meters are responsive to width.
- Inspector: defaults to the bundled `test_plugins/Dexed.vst3` at startup (was a hardcoded
  system plugin path), falling back to the last-loaded plugin if it isn't present.
- Inspector: repaints continuously so input is always processed promptly — a click that doesn't
  move the mouse no longer waits for the next event to register.
- Inspector: migrated off the egui 0.34 deprecated panel / rounding / `screen_rect` APIs.

### Fixed

- The builder's `sample_rate` / `block_size` are now applied to in-process plugins at load
  (they were ignored — plugins ran at the 44100/512 defaults while `Plugin::sample_rate()`
  reported the configured value).
- Inspector input lag / dropped clicks: the UI thread no longer touches the audio mutex during
  interaction at all. All control (MIDI, parameter edits) and all per-frame feedback (VU
  meters, MIDI monitor, editor parameter sync) now flow through the new lock-free
  `AudioHandle` side channels; the mutex is reserved for rare lifecycle ops. (An interim fix
  used `try_lock` for the per-frame reads.)
- Parameter edits made in a plugin's **own editor GUI** now affect the audio. The plugin
  reports these via `IComponentHandler::performEdit`; the host captured them for display but
  never routed them to the audio processor, so plugins that don't internally relay
  editor→processor changes (e.g. some dual-component synths) ignored GUI knob turns while
  presets still worked. `process()` now feeds those edits into the processor's input
  parameter queue.

## [0.2.1] - 2026-06-22

### Added

- `MidiEvent::from_midi_bytes` — parse a raw channel-voice MIDI message (status + data) into a
  `MidiEvent` (note on/off, CC, pitch bend, aftertouch), for forwarding hardware-controller MIDI.
- Inspector: a "MIDI Input Device" picker that forwards a connected controller's MIDI into the
  loaded plugin live — cross-platform via `midir` (CoreMIDI / ALSA / WinMM); device → plugin
  only, no feedback loop.

## [0.2.0] - 2026-06-22

A large, fully backward-compatible feature release: the public API only grows. Highlights are
real VST3 protocol coverage (transport, units, MIDI mapping, bus arrangements), live and
offline audio I/O, richer process isolation, metering, and a much more capable inspector.

### Added — library

- **Transport / `ProcessContext`**: the playhead now advances per block and advertises validity
  flags; `Vst3HostBuilder::tempo` / `time_signature` configure the transport.
- **Sample-accurate MIDI**: `Plugin::send_midi_event_at(event, sample_offset)`.
- **Sample-accurate parameter automation** is now carried across the process-isolation boundary.
- **Offline process mode**: `ProcessMode` + `Plugin::set_process_mode` (`kRealtime`/`kOffline`).
- **Runtime reconfigure**: `Plugin::reconfigure(sample_rate, block_size)`.
- **Bus-arrangement negotiation**: `audio::SpeakerArrangement` / `BusArrangements`,
  `Plugin::bus_arrangements` / `set_bus_arrangements`.
- **Units & programs**: `Plugin::get_units` (`IUnitInfo`).
- **MIDI controller mapping**: `Plugin::midi_cc_to_parameter` (`IMidiMapping`).
- **Latency / tail**: `Plugin::latency_samples` / `tail_samples`.
- **Presets**: `.vstpreset` load/save (`save_vstpreset` / `load_vstpreset`), JSON `PluginPreset`
  wrappers (`save_preset` / `load_preset`).
- **Live audio input / effect hosting**: `simple::play_with_input`, `play_with_input_backend`.
- **Offline render**: `simple::render_to_wav`, `render_to_wav_with_input`; dependency-free
  `audio::write_wav` / `read_wav`.
- **Test signals**: `audio::SignalSource` (sine / white-noise / WAV) + `InputSource`.
- **Metering**: `audio::PeakMeter` (falling ballistic + timed hold) and `RmsWindow`.
- **Denormal guard**: flush-to-zero / denormals-are-zero around processing (x86 MXCSR, ARM FPCR).
- **egui editor embedding** on Windows and Linux (in addition to macOS).
- **Process isolation**: configurable `Vst3HostBuilder::helper_path` (+ `VST3_HOST_HELPER_PATH`)
  and `response_timeout`; optional `auto_recover_plugins` with `Plugin::recovery_count`;
  bounded shutdown with SIGKILL fallback; GUI across the boundary on macOS.
- **Diagnostics**: actionable architecture-mismatch errors when loading a wrong-arch plugin on
  Windows/Linux (mirrors the macOS Mach-O diagnostic).
- **Input-stream buffer-size negotiation** for capture devices.

### Added — inspector

- Preset save/load, A/B preset compare, audio export to WAV, MIDI file (`.mid`) playback, and a
  parameter-automation demo.
- Session persistence (window size, last tab, MIDI channel, last-loaded plugin) and in-UI error
  surfacing.

### Changed

- Upgraded `egui` / `eframe` to 0.34.

### Fixed

- Playhead now advances during playback (was frozen).
- Crash when closing a plugin editor; UI input lag between events.
- Robustness hardening: poison-lock recovery, NaN-safe automation sort, empty-buffer RMS guard,
  non-finite meter input, MIDI offsets clamped to the actual block.
- Windows/Linux loaders resolve the `.vst3` bundle directory to the inner binary before loading.

### Docs

- New how-to guides: open/embed a plugin editor, sample-accurate automation, monitor audio
  levels; plus architecture and process-isolation explanations.

## [0.1.1] - 2026-06-21

- Relicensed to MIT and published to crates.io with no VST3 SDK build requirement (the `vst3`
  0.3 crate ships pre-generated bindings).

## [0.1.0] - 2026-06-21

- Initial release: safe VST3 hosting — discover, load, parameters, MIDI, audio playback, state
  save/restore, and process isolation.

[Unreleased]: https://github.com/HelgeSverre/rust-vst3-host/compare/v0.13.1...HEAD
[0.13.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.13.1
[0.13.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.13.0
[0.12.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.12.0
[0.11.3]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.11.3
[0.11.2]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.11.2
[0.11.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.11.1
[0.11.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.11.0
[0.10.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.10.0
[0.9.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.9.0
[0.8.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.8.0
[0.7.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.7.0
[0.6.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.6.1
[0.6.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.6.0
[0.5.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.5.0
[0.4.2]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.4.2
[0.4.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.4.1
[0.4.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.4.0
[0.3.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.3.0
[0.2.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.2.1
[0.2.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.2.0
[0.1.1]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.1.1
[0.1.0]: https://github.com/HelgeSverre/rust-vst3-host/releases/tag/v0.1.0
[#4]: https://github.com/HelgeSverre/rust-vst3-host/issues/4
[#6]: https://github.com/HelgeSverre/rust-vst3-host/issues/6
[#7]: https://github.com/HelgeSverre/rust-vst3-host/pull/7
[#8]: https://github.com/HelgeSverre/rust-vst3-host/issues/8
[#9]: https://github.com/HelgeSverre/rust-vst3-host/pull/9
[#10]: https://github.com/HelgeSverre/rust-vst3-host/pull/10
[#14]: https://github.com/HelgeSverre/rust-vst3-host/pull/14
[#16]: https://github.com/HelgeSverre/rust-vst3-host/pull/16
[#17]: https://github.com/HelgeSverre/rust-vst3-host/issues/17
[#18]: https://github.com/HelgeSverre/rust-vst3-host/issues/18
[#19]: https://github.com/HelgeSverre/rust-vst3-host/issues/19
[#21]: https://github.com/HelgeSverre/rust-vst3-host/pull/21
[#24]: https://github.com/HelgeSverre/rust-vst3-host/pull/24
[#25]: https://github.com/HelgeSverre/rust-vst3-host/issues/25
[#26]: https://github.com/HelgeSverre/rust-vst3-host/issues/26
[#27]: https://github.com/HelgeSverre/rust-vst3-host/issues/27
[#28]: https://github.com/HelgeSverre/rust-vst3-host/pull/28
[#29]: https://github.com/HelgeSverre/rust-vst3-host/issues/29
[#30]: https://github.com/HelgeSverre/rust-vst3-host/issues/30
[#31]: https://github.com/HelgeSverre/rust-vst3-host/issues/31
[#32]: https://github.com/HelgeSverre/rust-vst3-host/issues/32
[#33]: https://github.com/HelgeSverre/rust-vst3-host/issues/33
[#34]: https://github.com/HelgeSverre/rust-vst3-host/issues/34
[#35]: https://github.com/HelgeSverre/rust-vst3-host/issues/35
[#36]: https://github.com/HelgeSverre/rust-vst3-host/issues/36
[#37]: https://github.com/HelgeSverre/rust-vst3-host/issues/37
[#38]: https://github.com/HelgeSverre/rust-vst3-host/issues/38
[#39]: https://github.com/HelgeSverre/rust-vst3-host/issues/39
[#40]: https://github.com/HelgeSverre/rust-vst3-host/issues/40
[#41]: https://github.com/HelgeSverre/rust-vst3-host/issues/41
[#42]: https://github.com/HelgeSverre/rust-vst3-host/issues/42
[#43]: https://github.com/HelgeSverre/rust-vst3-host/issues/43
[#44]: https://github.com/HelgeSverre/rust-vst3-host/issues/44
[#45]: https://github.com/HelgeSverre/rust-vst3-host/issues/45
[#46]: https://github.com/HelgeSverre/rust-vst3-host/issues/46
[#47]: https://github.com/HelgeSverre/rust-vst3-host/issues/47
[#48]: https://github.com/HelgeSverre/rust-vst3-host/issues/48
[#49]: https://github.com/HelgeSverre/rust-vst3-host/issues/49
[#50]: https://github.com/HelgeSverre/rust-vst3-host/issues/50
[#51]: https://github.com/HelgeSverre/rust-vst3-host/issues/51
[#52]: https://github.com/HelgeSverre/rust-vst3-host/issues/52
[#53]: https://github.com/HelgeSverre/rust-vst3-host/issues/53
[#54]: https://github.com/HelgeSverre/rust-vst3-host/issues/54
[#55]: https://github.com/HelgeSverre/rust-vst3-host/issues/55
[#68]: https://github.com/HelgeSverre/rust-vst3-host/issues/68
[jasonstaczek]: https://github.com/jasonstaczek
[TY17-write]: https://github.com/TY17-write
[pchdev]: https://github.com/pchdev
[Rodvader8]: https://github.com/Rodvader8
[mikerodd]: https://github.com/mikerodd
[SaadAttieh]: https://github.com/SaadAttieh
