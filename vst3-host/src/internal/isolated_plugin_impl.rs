//! Process-isolated plugin implementation
//!
//! This module provides a PluginInternal implementation that forwards all
//! operations to a plugin running in a separate process via IPC.

use crate::{
    audio::{AudioBuffers, AudioBusConfig, AudioBusLayout, BusAudioBuffers},
    error::{Error, Result},
    midi::{MidiEvent, PluginEvent},
    parameters::Parameter,
    plugin::{PluginInfo, PluginInternal, StateContext},
    process_isolation::{
        DeferredCommandQueue, HelperGeneration, HelperProcessConfig, HostCommand, HostResponse,
        IsolationError, PluginHostProcess,
    },
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Plugin implementation that communicates with an isolated process
pub struct IsolatedPluginImpl {
    /// The process managing the isolated plugin
    process: Mutex<PluginHostProcess>,
    /// Plugin information
    info: PluginInfo,
    /// Current sample rate (also used to reload after a crash)
    sample_rate: f64,
    /// Current block size
    block_size: usize,
    /// Current process mode (replayed on post-crash reload, which resets the helper's
    /// plugin to the `Realtime` default).
    process_mode: crate::plugin::ProcessMode,
    /// Transport tempo (BPM) advertised in the helper's host `ProcessContext`
    /// (also used to reload after a crash).
    tempo: f64,
    /// Time signature numerator advertised in the helper's host `ProcessContext`.
    time_sig_numerator: i32,
    /// Time signature denominator advertised in the helper's host `ProcessContext`.
    time_sig_denominator: i32,
    /// Whether the transport is playing in the helper's host `ProcessContext`. A freshly
    /// loaded plugin starts out playing (the in-process default), so only a stopped transport
    /// needs replaying after a crash.
    is_playing: bool,
    /// Full host-owned transport mirror so recovery replays bar position, cycle bounds,
    /// recording/cycle flags, validity flags, and 1/32 time signatures faithfully.
    transport_state: crate::transport::TransportState,
    /// Whether the caller configured any extended `TransportState` field beyond the legacy
    /// `(tempo, time_sig, is_playing)` triple (controls whether `SetTransportState` is replayed
    /// on post-crash reload).
    has_explicit_transport_state: bool,
    /// Helper instance generation for invalidating stale deferred MIDI panic obligations across
    /// recovery.
    midi_generation: std::sync::atomic::AtomicU64,
    /// Generation on which a `MidiPanic` reported `MidiQueueFull`, cleared once panic succeeds or
    /// the helper recovers into a fresh generation.
    deferred_panic_generation: Mutex<Option<u64>>,
    /// Whether the plugin is currently processing
    is_processing: bool,
    /// Whether the plugin has an open editor (cleared automatically on helper replacement).
    has_open_editor: AtomicBool,
    /// Whether the user closed the helper-owned editor window via the OS close button.
    editor_closed_by_user: AtomicBool,
    /// Editor size reported by the helper when the GUI was created/resized (cleared on replacement).
    editor_size: Mutex<Option<(i32, i32)>>,
    /// Whether the attached helper editor reports resize support (cleared on replacement).
    editor_can_resize: Mutex<Option<bool>>,
    /// Total output audio channels (reported by the helper's introspection).
    output_channels: usize,
    /// Explicit bus arrangement override configured by the host (replayed on post-crash recovery).
    bus_arrangements: Option<(
        Vec<crate::audio::SpeakerArrangement>,
        Vec<crate::audio::SpeakerArrangement>,
    )>,
    /// Explicit bus activation overrides configured by the host (replayed in order on recovery).
    bus_active_overrides: Vec<(
        crate::audio::MediaType,
        crate::audio::BusDirection,
        i32,
        bool,
    )>,
    /// MIDI the plugin has emitted across the boundary, buffered for the host to poll
    /// (mirrors PluginImpl::output_midi). Pre-allocated to [`MAX_OUTPUT_MIDI`] so pushing
    /// inline events from the shared-memory realtime audio path performs zero allocations.
    output_events: Mutex<std::collections::VecDeque<PluginEvent>>,
    /// Helper spawn configuration (launch mode, private args, timeouts, stderr mode) reused
    /// verbatim when respawning after a crash.
    helper_config: HelperProcessConfig,
    /// Optional fixed-shape shared-memory realtime audio transport configuration (re-attached
    /// on post-crash recovery when enabled).
    #[cfg(feature = "process-isolation")]
    realtime_ipc_config: Option<crate::realtime_ipc::RealtimeTransportConfig>,
    /// Per-block deadline for shared-memory realtime audio transport.
    #[cfg(feature = "process-isolation")]
    realtime_ipc_deadline: Duration,
    /// Active shared-memory realtime audio transport client, if negotiated with the helper.
    #[cfg(feature = "process-isolation")]
    realtime_host: Mutex<Option<crate::realtime_ipc::RealtimeAudioHost>>,
    /// Set by the audio path when the shared-memory realtime transport suffers a terminal fault
    /// (e.g. deadline exceeded or disconnect), telling the control plane to terminate and
    /// recover the wedged helper rather than stranding `process()` permanently.
    rt_faulted: AtomicBool,
    /// Pre-allocated scratch buffer for output MIDI events decoded from shared memory on the
    /// audio callback hot path (zero allocations per block).
    #[cfg(feature = "process-isolation")]
    rt_output_midi_scratch: Vec<crate::realtime_ipc::SharedMidiEvent>,
    /// Pre-allocated scratch buffer for output parameter changes decoded from shared memory.
    #[cfg(feature = "process-isolation")]
    rt_output_param_scratch: Vec<crate::realtime_ipc::SharedParamChange>,
    /// When true, a crashed/hung helper is transparently respawned+reloaded and the command
    /// retried (on the control plane only — never on the audio-thread `process()` path).
    auto_recover: bool,
    /// Max respawn+retry cycles per command when `auto_recover` is on.
    auto_recover_max_retries: u32,
    /// Count of successful recoveries (manual or automatic). Lets a caller detect that the
    /// plugin was respawned+reloaded (and thus reset to defaults) even when auto-recover
    /// swallowed the crash and returned `Ok`.
    recovery_count: AtomicU64,
    /// Monotonic helper instance/fault generation. Advances whenever the helper suffers a
    /// terminal failure or is replaced during recovery, invalidating any deferred operations
    /// captured for an earlier helper instance.
    generation: AtomicU64,
    /// Bounded queue of generation-stamped deferred operations that are invalidated across
    /// terminal helper failures and recovery/replacement.
    deferred: Mutex<DeferredCommandQueue>,
    /// Latched while [`Self::poll`] is failing, so a host polling every UI frame logs the
    /// helper's death once rather than once per frame. Cleared by the next successful poll.
    poll_error_logged: AtomicBool,
}

/// Cap on buffered output MIDI, matching the in-process path's MAX_OUTPUT_MIDI.
const MAX_OUTPUT_MIDI: usize = 4096;

/// Pause between auto-recover attempts whose respawn+reload itself failed, so a helper that
/// cannot start at all is not hammered for the whole retry budget.
const RECOVERY_RETRY_BACKOFF: Duration = Duration::from_millis(250);

impl IsolatedPluginImpl {
    /// Create a new isolated plugin implementation
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        process: PluginHostProcess,
        info: PluginInfo,
        sample_rate: f64,
        block_size: usize,
        tempo: f64,
        time_sig_numerator: i32,
        time_sig_denominator: i32,
        output_channels: usize,
        helper_config: HelperProcessConfig,
        auto_recover: bool,
        auto_recover_max_retries: u32,
    ) -> Self {
        let initial_generation = process.generation().get();
        Self {
            process: Mutex::new(process),
            info,
            sample_rate,
            block_size,
            process_mode: crate::plugin::ProcessMode::Realtime,
            tempo,
            time_sig_numerator,
            time_sig_denominator,
            is_playing: true,
            transport_state: crate::transport::TransportState::default()
                .with_tempo(Some(tempo))
                .with_time_signature(Some(crate::transport::TimeSignature {
                    numerator: time_sig_numerator,
                    denominator: time_sig_denominator,
                })),
            has_explicit_transport_state: false,
            midi_generation: std::sync::atomic::AtomicU64::new(1),
            deferred_panic_generation: Mutex::new(None),
            is_processing: false,
            has_open_editor: AtomicBool::new(false),
            editor_closed_by_user: AtomicBool::new(false),
            editor_size: Mutex::new(None),
            editor_can_resize: Mutex::new(None),
            output_channels,
            bus_arrangements: None,
            bus_active_overrides: Vec::new(),
            output_events: Mutex::new(std::collections::VecDeque::with_capacity(MAX_OUTPUT_MIDI)),
            helper_config,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_config: None,
            #[cfg(feature = "process-isolation")]
            realtime_ipc_deadline: crate::realtime_ipc::DEFAULT_RT_BLOCK_DEADLINE,
            #[cfg(feature = "process-isolation")]
            realtime_host: Mutex::new(None),
            rt_faulted: AtomicBool::new(false),
            #[cfg(feature = "process-isolation")]
            rt_output_midi_scratch: Vec::new(),
            #[cfg(feature = "process-isolation")]
            rt_output_param_scratch: Vec::new(),
            auto_recover,
            auto_recover_max_retries,
            recovery_count: AtomicU64::new(0),
            generation: AtomicU64::new(initial_generation),
            deferred: Mutex::new(DeferredCommandQueue::default()),
            poll_error_logged: AtomicBool::new(false),
        }
    }

    /// Return the current monotonic helper instance/fault generation.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation(&self) -> HelperGeneration {
        HelperGeneration::from_raw(self.generation.load(Ordering::Acquire))
    }

    /// Enable and negotiate the bounded shared-memory realtime audio transport with the helper.
    ///
    /// Returns `Ok(true)` when shared-memory transport is active, or `Ok(false)` when the helper
    /// or platform does not support it (cleanly retaining the JSON pipe fallback).
    #[cfg(feature = "process-isolation")]
    pub(crate) fn enable_realtime_ipc(
        &mut self,
        config: crate::realtime_ipc::RealtimeTransportConfig,
        deadline: Duration,
    ) -> Result<bool> {
        let layout = config
            .validate()
            .map_err(|e| Error::InvalidParameter(e.to_string()))?;
        self.realtime_ipc_config = Some(config);
        self.realtime_ipc_deadline = deadline;
        self.rt_output_midi_scratch
            .resize(layout.config.max_output_midi as usize, Default::default());
        self.rt_output_param_scratch
            .resize(layout.config.max_output_params as usize, Default::default());

        let mut process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {e}")))?;
        let attached = Self::negotiate_realtime_transport(&mut process, config, deadline);
        drop(process);

        let is_active = attached.is_some();
        if let Ok(mut slot) = self.realtime_host.lock() {
            *slot = attached;
        }
        Ok(is_active)
    }

    /// Returns `true` when the shared-memory realtime audio transport is currently attached and
    /// healthy.
    #[cfg(all(test, feature = "process-isolation"))]
    pub(crate) fn is_realtime_ipc_active(&self) -> bool {
        self.realtime_host
            .lock()
            .ok()
            .is_some_and(|slot| slot.as_ref().is_some_and(|rt| !rt.is_faulted()))
    }

    #[cfg(feature = "process-isolation")]
    fn negotiate_realtime_transport(
        process: &mut PluginHostProcess,
        config: crate::realtime_ipc::RealtimeTransportConfig,
        deadline: Duration,
    ) -> Option<crate::realtime_ipc::RealtimeAudioHost> {
        if !crate::realtime_ipc::is_supported_platform() || !process.supports_realtime_ipc() {
            log::debug!("isolation: realtime SHM IPC unavailable; keeping JSON audio transport");
            return None;
        }
        let generation = process.generation().get();
        let mut rt_host =
            match crate::realtime_ipc::RealtimeAudioHost::create(config, generation, deadline) {
                Ok(host) => host,
                Err(err) => {
                    log::warn!(
                    "isolation: failed to initialize shared-memory realtime transport ({err}); \
                     falling back to JSON audio transport"
                );
                    return None;
                }
            };
        rt_host.set_helper_eof_flag(process.liveness_eof_flag());
        let descriptor = rt_host.descriptor().clone();
        match process.send_command_typed(HostCommand::AttachRealtimeTransport {
            descriptor,
            config,
            generation,
        }) {
            Ok(HostResponse::RealtimeTransportAttached {
                generation: ack_gen,
            }) if ack_gen == generation => Some(rt_host),
            Ok(other) => {
                log::warn!(
                    "isolation: helper declined realtime SHM transport ({other:?}); \
                     falling back to JSON audio transport"
                );
                rt_host.close();
                None
            }
            Err(err) => {
                log::warn!(
                    "isolation: realtime SHM transport attach failed ({err}); \
                     falling back to JSON audio transport"
                );
                rt_host.close();
                None
            }
        }
    }

    /// Map a hot-path [`RealtimeIpcError`](crate::realtime_ipc::RealtimeIpcError) into a
    /// non-allocating [`Error`] variant.
    #[cfg(feature = "process-isolation")]
    fn map_realtime_ipc_error(&self, err: crate::realtime_ipc::RealtimeIpcError) -> Error {
        use crate::realtime_ipc::RealtimeIpcError;
        match err {
            RealtimeIpcError::NotProcessing => Error::NotProcessing,
            RealtimeIpcError::ProcessFailed(code) => Error::ProcessFailed(code),
            RealtimeIpcError::DeadlineExceeded(_) => {
                self.rt_faulted.store(true, Ordering::Release);
                self.advance_generation_and_invalidate(None);
                Error::PluginTimeout
            }
            RealtimeIpcError::HelperDisconnected
            | RealtimeIpcError::TransportFaulted
            | RealtimeIpcError::StaleGeneration { .. }
            | RealtimeIpcError::StaleSequence { .. }
            | RealtimeIpcError::HelperInternalError(_)
            | RealtimeIpcError::InvalidLayout { .. }
            | RealtimeIpcError::BoundsExceeded { .. }
            | RealtimeIpcError::Io(_)
            | RealtimeIpcError::UnsupportedPlatform => {
                self.rt_faulted.store(true, Ordering::Release);
                self.advance_generation_and_invalidate(None);
                Error::PluginCrashed
            }
        }
    }

    /// Push inline decoded MIDI events from the shared-memory scratch slice into the
    /// pre-allocated `output_events` ring without performing any heap allocation.
    #[cfg(feature = "process-isolation")]
    fn record_rt_output_midi(
        output_events: &Mutex<std::collections::VecDeque<PluginEvent>>,
        scratch: &[crate::realtime_ipc::SharedMidiEvent],
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        if let Ok(mut buf) = output_events.lock() {
            for shared in scratch.iter().take(count) {
                if let Some(ev) = shared.to_plugin_event() {
                    if buf.len() >= MAX_OUTPUT_MIDI {
                        buf.pop_front();
                    }
                    buf.push_back(ev);
                }
            }
        }
    }

    /// Advance the fault/instance generation and invalidate any deferred operations bound to
    /// older generations so they can never replay into a replacement helper.
    ///
    /// When `exact_replacement` is `None` (fault), allocates from the same global monotonic
    /// [`HelperGeneration::allocate`] counter that [`PluginHostProcess`] uses on spawn so a
    /// freshly spawned replacement always gets a strictly newer generation. When
    /// `exact_replacement` is `Some(gen)`, adopts `gen` directly so `self.generation()` stays
    /// synchronized with `process.generation()`.
    fn advance_generation_and_invalidate(
        &self,
        exact_replacement: Option<HelperGeneration>,
    ) -> HelperGeneration {
        let target_raw = exact_replacement
            .unwrap_or_else(HelperGeneration::allocate)
            .get();
        let mut current = self.generation.load(Ordering::Acquire);
        loop {
            let target = current.max(target_raw);
            match self.generation.compare_exchange_weak(
                current,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let next = HelperGeneration::from_raw(target);
                    if let Ok(mut deferred) = self.deferred.lock() {
                        deferred.invalidate_older_than(next);
                    }
                    if let Ok(mut pending) = self.deferred_panic_generation.lock() {
                        *pending = None;
                    }
                    return next;
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Map a typed [`IsolationError`] into the library [`Error`], advancing the generation and
    /// invalidating deferred operations ONLY on terminal helper failures.
    ///
    /// Typed [`IsolationError::TransientOverload`] and [`IsolationError::UnsupportedCommand`]
    /// leave the helper alive and keep the current generation intact so callers (and
    /// `auto_recover`) never confuse backpressure with a crashed helper.
    fn map_isolation_error(&self, error: IsolationError) -> Error {
        if error.is_terminal_helper_failure() {
            self.advance_generation_and_invalidate(None);
        }
        match error {
            IsolationError::Crashed(_) | IsolationError::NotRunning => Error::PluginCrashed,
            IsolationError::Timeout(_) => Error::PluginTimeout,
            IsolationError::TransientOverload {
                message,
                retry_after,
            } => match retry_after {
                Some(delay) => Error::ProcessError(format!(
                    "Transient helper overload (retry after {:?}): {message}",
                    delay
                )),
                None => Error::ProcessError(format!("Transient helper overload: {message}")),
            },
            IsolationError::UnsupportedCommand { command, message } => {
                Error::Other(format!("Unsupported helper command {command}: {message}"))
            }
            IsolationError::ProtocolMismatch(message) => {
                Error::ProcessError(format!("Helper protocol mismatch: {message}"))
            }
            IsolationError::MalformedReply(message) => {
                Error::ProcessError(format!("Malformed helper reply: {message}"))
            }
            IsolationError::StaleGeneration { expected, actual } => Error::ProcessError(format!(
                "Stale helper generation: expected {expected}, active is {actual}"
            )),
            IsolationError::Plugin(message) => Error::Other(format!("IPC error: {message}")),
            IsolationError::Io(err) => Error::IoError(err),
            IsolationError::Serialization(err) => {
                Error::Other(format!("IPC serialization error: {err}"))
            }
            IsolationError::UnexpectedResponse => {
                Error::Other("Unexpected response from helper".to_string())
            }
        }
    }

    /// Enqueue a deferred command bound to the currently active helper generation.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn defer_command(&self, command: HostCommand) -> Result<HelperGeneration> {
        let process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {e}")))?;
        if !process.is_alive() {
            self.advance_generation_and_invalidate(None);
            return Err(Error::PluginCrashed);
        }
        let gen = process.generation();
        let mut deferred = self
            .deferred
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock deferred queue: {e}")))?;
        if !deferred.enqueue(gen, command) {
            return Err(Error::ProcessError(
                "Deferred helper command queue is full".to_string(),
            ));
        }
        Ok(gen)
    }

    /// Flush deferred commands that still match the live helper's generation, discarding any
    /// invalidated entries captured in older generations.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn flush_deferred(&self) -> Result<usize> {
        let mut process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {e}")))?;
        let mut deferred = self
            .deferred
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock deferred queue: {e}")))?;
        deferred
            .flush(&mut process)
            .map_err(|error| self.map_isolation_error(error))
    }

    /// Send a command only if the helper is still at `expected` generation; rejects stale
    /// operations without touching a recovered/replaced helper.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn send_command_once_for_generation(
        &self,
        expected: HelperGeneration,
        command: HostCommand,
    ) -> Result<HostResponse> {
        let mut process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {e}")))?;
        process
            .send_command_for_generation(expected, command)
            .map_err(|error| self.map_isolation_error(error))
    }

    /// Send a command once, with NO recovery.
    ///
    /// Maps a dead/crashed/hung helper to a typed [`Error::PluginCrashed`] /
    /// [`Error::PluginTimeout`] (the host process stays alive). Typed transient overload and
    /// unsupported-command responses stay distinct from terminal helper failures. This is the
    /// path used by `process()` on the audio thread, where a synchronous respawn+reload would
    /// stall it for hundreds of milliseconds — so it never recovers inline.
    fn send_command_once(&self, command: HostCommand) -> Result<HostResponse> {
        let mut process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {}", e)))?;

        if self.rt_faulted.load(Ordering::Acquire) {
            process.kill_for_fault();
            return Err(Error::PluginCrashed);
        }

        process
            .send_command_typed(command)
            .map_err(|error| self.map_isolation_error(error))
    }

    /// Send a command, transparently respawning + reloading the helper and retrying on a
    /// crash/timeout when `auto_recover` is enabled (control-plane commands only).
    ///
    /// On its own (auto-recover off) this is just [`Self::send_command_once`]; the caller can
    /// still recover manually via [`PluginInternal::recover`].
    ///
    /// Recovery holds the process mutex across the whole respawn + reload, which takes as
    /// long as loading the plugin binary does (tens to hundreds of milliseconds, sometimes
    /// more). An audio callback calling `process()` concurrently blocks on that mutex for the
    /// duration and will glitch — recovery is a control-plane operation, and there is no way
    /// to swap the helper underneath a caller that is mid-command.
    fn send_command(&self, command: HostCommand) -> Result<HostResponse> {
        if !self.auto_recover {
            return self.send_command_once(command);
        }
        // A timed-out load or state command already cost a full (long) deadline and a SIGKILL;
        // replaying it against each fresh helper would just repeat that, so only crashes are
        // worth retrying for those.
        let slow = crate::process_isolation::is_slow_command(&command);
        let mut attempt: u32 = 0;
        loop {
            match self.send_command_once(command.clone()) {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    let recoverable = match e {
                        Error::PluginCrashed => true,
                        Error::PluginTimeout => !slow,
                        _ => false,
                    };
                    if !recoverable || attempt >= self.auto_recover_max_retries {
                        return Err(e);
                    }
                    attempt += 1;
                    log::warn!(
                        "isolated plugin crashed/hung ({e}); auto-recover attempt {attempt}/{}",
                        self.auto_recover_max_retries
                    );
                    if let Err(recovery_error) = self.recover_locked() {
                        // A respawn whose reload dies inside the plugin's own initialization
                        // is the same flake the original crash was, so it spends one of the
                        // caller's attempts rather than ending the loop outright. Only an
                        // exhausted budget gives up — and it reports the crash the caller
                        // actually hit, not the recovery's echo of it.
                        log::warn!(
                            "isolated plugin recovery attempt {attempt}/{} failed \
                             ({recovery_error})",
                            self.auto_recover_max_retries
                        );
                        if attempt >= self.auto_recover_max_retries {
                            return Err(e);
                        }
                        std::thread::sleep(RECOVERY_RETRY_BACKOFF);
                    }
                }
            }
        }
    }
}

impl IsolatedPluginImpl {
    /// Expect a `Success` response, mapping anything else to an error.
    fn expect_success(&self, command: HostCommand, what: &str) -> Result<()> {
        match self.send_command(command)? {
            HostResponse::Success { .. } => Ok(()),
            HostResponse::MidiQueueFull => Err(Error::MidiQueueFull),
            HostResponse::Error { message } => Err(Error::Other(format!("{what}: {message}"))),
            _ => Err(Error::Other(format!("{what}: unexpected response"))),
        }
    }

    /// Run a poll command whose `PluginInternal` signature has no way to report failure.
    ///
    /// These accessors return "nothing to report" (an empty `Vec`, default flags) on the
    /// happy path, which is indistinguishable from a helper that just died — so the transport
    /// error is logged here instead of vanishing. It is logged **once per death**: the flag
    /// latches on the first failure and is cleared by the next successful poll, so a host
    /// polling every UI frame gets one line, not sixty a second.
    ///
    /// The death itself is not swallowed. [`PluginHostProcess`] latches its `dead` flag on the
    /// failing exchange and answers every later command with [`IsolationError::NotRunning`],
    /// which [`Self::map_isolation_error`] maps to [`Error::PluginCrashed`] — so the next
    /// fallible command (or [`PluginInternal::recover`]) still surfaces it. With auto-recover
    /// enabled, a poll is itself a control-plane command and will respawn+reload the helper.
    fn poll<T>(
        &self,
        command: HostCommand,
        what: &str,
        extract: impl FnOnce(HostResponse) -> Option<T>,
    ) -> Option<T> {
        let outcome = match self.send_command(command) {
            Ok(response) => extract(response).ok_or_else(|| "unexpected response".to_string()),
            Err(error) => Err(error.to_string()),
        };
        use std::sync::atomic::Ordering;
        match outcome {
            Ok(value) => {
                self.poll_error_logged.store(false, Ordering::Relaxed);
                Some(value)
            }
            Err(reason) => {
                if !self.poll_error_logged.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "isolated {what} reported nothing: {reason}. The helper is not \
                         answering; the next fallible command will surface the failure."
                    );
                }
                None
            }
        }
    }
}

impl PluginInternal for IsolatedPluginImpl {
    fn midi_controller_assignments(
        &self,
        direction: crate::audio::BusDirection,
    ) -> Result<Vec<crate::midi::MidiControllerAssignment>> {
        match self.send_command(HostCommand::MidiControllerAssignments { direction })? {
            HostResponse::MidiControllerAssignments { assignments } => Ok(assignments),
            HostResponse::Error { message } => Err(Error::Other(message)),
            _ => Err(Error::Other(
                "unexpected MidiControllerAssignments response".into(),
            )),
        }
    }
    fn send_midi_controller_at(
        &mut self,
        bus: i32,
        channel: crate::midi::MidiChannel,
        controller: crate::midi::MidiController,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SendMidiControllerAt {
                bus,
                channel,
                controller,
                value,
                sample_offset,
            },
            "SendMidiControllerAt",
        )
    }
    fn notify_live_midi_controller(
        &mut self,
        bus: i32,
        channel: crate::midi::MidiChannel,
        controller: crate::midi::MidiController,
    ) -> Result<bool> {
        match self.send_command(HostCommand::NotifyLiveMidiController {
            bus,
            channel,
            controller,
        })? {
            HostResponse::NotifyLiveMidiController { accepted } => Ok(accepted),
            HostResponse::Error { message } => Err(Error::Other(message)),
            _ => Err(Error::Other(
                "unexpected NotifyLiveMidiController response".into(),
            )),
        }
    }
    fn send_live_midi_event(&mut self, event: crate::midi::MidiEvent) -> Result<()> {
        self.expect_success(
            HostCommand::SendLiveMidiEvent { event },
            "SendLiveMidiEvent",
        )
    }
    fn keyswitches(
        &self,
        bus: i32,
        channel: crate::midi::MidiChannel,
    ) -> Result<Vec<crate::midi::KeyswitchInfo>> {
        match self.send_command(HostCommand::Keyswitches { bus, channel })? {
            HostResponse::Keyswitches { keyswitches } => Ok(keyswitches),
            HostResponse::Error { message } => Err(Error::Other(message)),
            _ => Err(Error::Other("unexpected Keyswitches response".into())),
        }
    }

    fn set_transport_position(&mut self, position: crate::plugin::TransportPosition) -> Result<()> {
        self.expect_success(
            HostCommand::SetTransportPosition { position },
            "SetTransportPosition",
        )?;
        self.transport_state.set_position(position);
        self.has_explicit_transport_state = true;
        Ok(())
    }
    fn transport_position(&self) -> Result<crate::plugin::TransportPosition> {
        self.poll(
            HostCommand::TransportPosition,
            "TransportPosition",
            |response| match response {
                HostResponse::TransportPosition { position } => Some(position),
                _ => None,
            },
        )
        .ok_or_else(|| Error::Other("TransportPosition: unavailable".into()))
    }
    fn set_transport_state(&mut self, state: crate::transport::TransportState) -> Result<()> {
        self.expect_success(
            HostCommand::SetTransportState { state },
            "SetTransportState",
        )?;
        self.transport_state = state;
        self.has_explicit_transport_state = true;
        if let Some(tempo) = state.tempo {
            self.tempo = tempo;
        }
        if let Some(ts) = state.time_signature {
            self.time_sig_numerator = ts.numerator;
            self.time_sig_denominator = ts.denominator;
        }
        self.is_playing = state.playing;
        Ok(())
    }
    fn transport_state(&self) -> Result<crate::transport::TransportState> {
        match self.send_command(HostCommand::TransportState)? {
            HostResponse::TransportState { state } => Ok(state),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("TransportState: {message}")))
            }
            _ => Err(Error::Other(
                "TransportState: unexpected response".to_string(),
            )),
        }
    }
    fn continuous_time_samples(&self) -> Result<i64> {
        match self.send_command(HostCommand::ContinuousTimeSamples)? {
            HostResponse::ContinuousTimeSamples { samples } => Ok(samples),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("ContinuousTimeSamples: {message}")))
            }
            _ => Err(Error::Other(
                "ContinuousTimeSamples: unexpected response".to_string(),
            )),
        }
    }
    fn set_recording(&mut self, recording: bool) -> Result<()> {
        self.expect_success(HostCommand::SetRecording { recording }, "SetRecording")?;
        self.transport_state.recording = recording;
        self.has_explicit_transport_state = true;
        Ok(())
    }
    fn set_cycle(
        &mut self,
        active: bool,
        cycle: Option<crate::transport::TransportCycle>,
    ) -> Result<()> {
        self.expect_success(HostCommand::SetCycle { active, cycle }, "SetCycle")?;
        self.transport_state.cycle_active = active;
        self.transport_state.cycle = cycle;
        self.transport_state.validity.cycle = cycle.is_some();
        self.has_explicit_transport_state = true;
        Ok(())
    }
    fn set_bar_position(&mut self, bar_position_music: Option<f64>) -> Result<()> {
        self.expect_success(
            HostCommand::SetBarPosition { bar_position_music },
            "SetBarPosition",
        )?;
        self.transport_state.bar_position_music = bar_position_music;
        self.transport_state.validity.bar_position = bar_position_music.is_some();
        self.has_explicit_transport_state = true;
        Ok(())
    }

    fn set_parameter(&mut self, id: u32, value: f64) -> Result<()> {
        self.expect_success(HostCommand::SetParameter { id, value }, "SetParameter")
    }

    fn set_parameter_at(&mut self, id: u32, value: f64, sample_offset: i32) -> Result<()> {
        self.expect_success(
            HostCommand::SetParameterAt {
                id,
                value,
                offset: sample_offset,
            },
            "SetParameterAt",
        )
    }

    fn set_parameter_batch(
        &mut self,
        changes: &[crate::parameters::ParameterChange],
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SetParameterBatch {
                changes: changes.to_vec(),
            },
            "SetParameterBatch",
        )
    }

    fn set_tempo(&mut self, bpm: f64) -> Result<()> {
        self.expect_success(HostCommand::SetTempo { bpm }, "SetTempo")?;
        // Track the accepted transport state so a post-crash reload replays it instead of the
        // load-time settings. Only on success, so a rejected change can't desync the copy.
        self.tempo = bpm;
        self.transport_state.tempo = Some(bpm);
        self.transport_state.validity.tempo = true;
        Ok(())
    }

    fn set_time_signature(&mut self, numerator: i32, denominator: i32) -> Result<()> {
        self.expect_success(
            HostCommand::SetTimeSignature {
                numerator,
                denominator,
            },
            "SetTimeSignature",
        )?;
        self.time_sig_numerator = numerator;
        self.time_sig_denominator = denominator;
        self.transport_state.time_signature = Some(crate::transport::TimeSignature {
            numerator,
            denominator,
        });
        self.transport_state.validity.time_signature = true;
        Ok(())
    }

    fn set_playing(&mut self, playing: bool) -> Result<()> {
        self.expect_success(HostCommand::SetPlaying { playing }, "SetPlaying")?;
        self.is_playing = playing;
        self.transport_state.playing = playing;
        Ok(())
    }

    fn get_parameter(&self, id: u32) -> Result<f64> {
        match self.send_command(HostCommand::GetParameter { id })? {
            HostResponse::ParameterValue { value } => Ok(value),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("GetParameter: {message}")))
            }
            _ => Err(Error::Other(
                "GetParameter: unexpected response".to_string(),
            )),
        }
    }

    fn get_all_parameters(&self) -> Result<Vec<Parameter>> {
        match self.send_command(HostCommand::GetAllParameters)? {
            HostResponse::Parameters { params } => Ok(params),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("GetAllParameters: {message}")))
            }
            _ => Err(Error::Other(
                "GetAllParameters: unexpected response".to_string(),
            )),
        }
    }

    fn format_parameter(&self, id: u32, normalized: f64) -> Result<String> {
        match self.send_command(HostCommand::FormatParameter { id, normalized })? {
            HostResponse::ParameterString { value } => Ok(value),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("FormatParameter: {message}")))
            }
            _ => Err(Error::Other(
                "FormatParameter: unexpected response".to_string(),
            )),
        }
    }

    fn process(&mut self, buffers: &mut AudioBuffers) -> Result<()> {
        #[cfg(feature = "process-isolation")]
        {
            if let Ok(slot) = self.realtime_host.get_mut() {
                if let Some(rt) = slot.as_mut() {
                    match rt.process_audio_buffers(
                        buffers,
                        &[],
                        &[],
                        &mut self.rt_output_midi_scratch,
                        &mut self.rt_output_param_scratch,
                        0,
                    ) {
                        Ok(report) => {
                            Self::record_rt_output_midi(
                                &self.output_events,
                                &self.rt_output_midi_scratch,
                                report.output_midi_count,
                            );
                            return Ok(());
                        }
                        // Block shape exceeds the fixed SHM capacity: fall back cleanly to JSON.
                        Err(crate::realtime_ipc::RealtimeIpcError::BoundsExceeded { .. }) => {}
                        Err(err) => return Err(self.map_realtime_ipc_error(err)),
                    }
                }
            }
        }

        let frames = buffers
            .outputs
            .first()
            .map(|c| c.len())
            .unwrap_or(self.block_size);

        // Audio-thread path: never auto-recover inline (a respawn would stall the callback).
        let response = self.send_command_once(HostCommand::Process {
            inputs: buffers.inputs.clone(),
            frames: frames as u32,
        })?;

        match response {
            HostResponse::AudioOutput {
                outputs,
                output_events,
            } => {
                for (ch_idx, output_channel) in buffers.outputs.iter_mut().enumerate() {
                    if let Some(src) = outputs.get(ch_idx) {
                        let n = output_channel.len().min(src.len());
                        output_channel[..n].copy_from_slice(&src[..n]);
                        for s in &mut output_channel[n..] {
                            *s = 0.0;
                        }
                    } else {
                        output_channel.fill(0.0);
                    }
                }
                // Buffer any MIDI the plugin emitted this block for the host to poll.
                if !output_events.is_empty() {
                    if let Ok(mut buf) = self.output_events.lock() {
                        for ev in output_events {
                            if buf.len() >= MAX_OUTPUT_MIDI {
                                buf.pop_front();
                            }
                            buf.push_back(ev);
                        }
                    }
                }
                Ok(())
            }
            HostResponse::Error { message } => {
                Err(Error::ProcessError(format!("Process error: {}", message)))
            }
            _ => Err(Error::Other(
                "Unexpected response from process command".to_string(),
            )),
        }
    }

    fn audio_bus_layout(&self) -> Result<AudioBusLayout> {
        match self.send_command(HostCommand::AudioBusLayout)? {
            HostResponse::AudioBusLayout { layout } => Ok(layout),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("AudioBusLayout: {message}")))
            }
            _ => Err(Error::Other(
                "AudioBusLayout: unexpected response".to_string(),
            )),
        }
    }

    fn process_buses(&mut self, buffers: &mut BusAudioBuffers) -> Result<()> {
        #[cfg(feature = "process-isolation")]
        {
            if let Ok(slot) = self.realtime_host.get_mut() {
                if let Some(rt) = slot.as_mut() {
                    match rt.process_bus_audio_buffers(
                        buffers,
                        &[],
                        &[],
                        &mut self.rt_output_midi_scratch,
                        &mut self.rt_output_param_scratch,
                        0,
                    ) {
                        Ok(report) => {
                            Self::record_rt_output_midi(
                                &self.output_events,
                                &self.rt_output_midi_scratch,
                                report.output_midi_count,
                            );
                            return Ok(());
                        }
                        Err(crate::realtime_ipc::RealtimeIpcError::BoundsExceeded { .. }) => {}
                        Err(err) => return Err(self.map_realtime_ipc_error(err)),
                    }
                }
            }
        }

        let frames = buffers
            .outputs
            .iter()
            .chain(&buffers.inputs)
            .flat_map(|bus| &bus.channels)
            .map(Vec::len)
            .next()
            .unwrap_or(buffers.block_size);
        let outputs = buffers
            .outputs
            .iter()
            .map(|bus| AudioBusConfig {
                channel_count: bus.channels.len(),
                active: bus.active,
            })
            .collect();
        let response = self.send_command_once(HostCommand::ProcessBuses {
            inputs: buffers.inputs.clone(),
            outputs,
            frames: frames as u32,
        })?;
        match response {
            HostResponse::BusAudioOutput {
                outputs,
                output_events,
            } => {
                for (destination_bus, source_bus) in buffers.outputs.iter_mut().zip(&outputs) {
                    for (destination, source) in destination_bus
                        .channels
                        .iter_mut()
                        .zip(&source_bus.channels)
                    {
                        let count = destination.len().min(source.len());
                        destination[..count].copy_from_slice(&source[..count]);
                        destination[count..].fill(0.0);
                    }
                }
                for destination_bus in buffers.outputs.iter_mut().skip(outputs.len()) {
                    for destination in &mut destination_bus.channels {
                        destination.fill(0.0);
                    }
                }
                if !output_events.is_empty() {
                    if let Ok(mut queued) = self.output_events.lock() {
                        for ev in output_events {
                            if queued.len() >= MAX_OUTPUT_MIDI {
                                queued.pop_front();
                            }
                            queued.push_back(ev);
                        }
                    }
                }
                Ok(())
            }
            HostResponse::Error { message } => Err(Error::ProcessError(format!(
                "ProcessBuses error: {message}"
            ))),
            _ => Err(Error::Other(
                "ProcessBuses: unexpected response".to_string(),
            )),
        }
    }

    fn send_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        self.expect_success(HostCommand::SendMidi { event }, "SendMidi")
    }

    fn send_midi_event_at(&mut self, event: MidiEvent, sample_offset: i32) -> Result<()> {
        self.expect_success(
            HostCommand::SendMidiAt {
                event,
                sample_offset,
            },
            "SendMidiAt",
        )
    }

    fn send_midi_note_tuned_at(
        &mut self,
        note: u8,
        velocity: u8,
        channel: crate::midi::MidiChannel,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SendMidiNoteTunedAt {
                channel: channel.as_index(),
                note,
                velocity,
                tuning_cents,
                sample_offset,
            },
            "SendMidiNoteTunedAt",
        )
    }

    fn send_plugin_event(&mut self, event: PluginEvent) -> Result<()> {
        self.expect_success(HostCommand::SendPluginEvent { event }, "SendPluginEvent")
    }

    fn midi_panic(&mut self) -> Result<()> {
        let generation = self
            .midi_generation
            .load(std::sync::atomic::Ordering::Acquire);
        match self.expect_success(HostCommand::MidiPanic, "MidiPanic") {
            Ok(()) => {
                if let Ok(mut pending) = self.deferred_panic_generation.lock() {
                    *pending = None;
                }
                Ok(())
            }
            Err(Error::MidiQueueFull) => {
                if let Ok(mut pending) = self.deferred_panic_generation.lock() {
                    *pending = Some(generation);
                }
                Err(Error::MidiQueueFull)
            }
            Err(other) => Err(other),
        }
    }

    fn set_bus_active(
        &mut self,
        media_type: crate::audio::MediaType,
        direction: crate::audio::BusDirection,
        bus_index: i32,
        active: bool,
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SetBusActive {
                media_type,
                direction,
                bus_index,
                active,
            },
            "SetBusActive",
        )?;
        if let Some(existing) = self
            .bus_active_overrides
            .iter_mut()
            .find(|(m, d, idx, _)| *m == media_type && *d == direction && *idx == bus_index)
        {
            existing.3 = active;
        } else {
            self.bus_active_overrides
                .push((media_type, direction, bus_index, active));
        }
        Ok(())
    }

    fn bus_arrangements(&self) -> Result<crate::audio::BusArrangements> {
        match self.send_command(HostCommand::BusArrangements)? {
            HostResponse::BusArrangements { arrangements } => Ok(arrangements),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("BusArrangements: {message}")))
            }
            _ => Err(Error::Other(
                "BusArrangements: unexpected response".to_string(),
            )),
        }
    }

    fn set_bus_arrangements(
        &mut self,
        inputs: &[crate::audio::SpeakerArrangement],
        outputs: &[crate::audio::SpeakerArrangement],
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SetBusArrangements {
                inputs: inputs.to_vec(),
                outputs: outputs.to_vec(),
            },
            "SetBusArrangements",
        )?;
        self.bus_arrangements = Some((inputs.to_vec(), outputs.to_vec()));
        // The negotiated layout may have changed the channel count: refresh the cached
        // total from what the helper's plugin actually applied (it may decline a request
        // and keep its own arrangement), so output_channel_count() stays live like the
        // in-process implementation's getBusInfo query.
        if let Ok(HostResponse::BusArrangements { arrangements }) =
            self.send_command(HostCommand::BusArrangements)
        {
            self.output_channels = arrangements.outputs.iter().map(|a| a.channel_count()).sum();
        }
        Ok(())
    }

    fn note_on(
        &mut self,
        channel: crate::midi::MidiChannel,
        note: u8,
        velocity: u8,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        self.note_on_tuned(channel, note, velocity, 0.0, sample_offset)
    }

    fn note_on_tuned(
        &mut self,
        channel: crate::midi::MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        // The helper owns the real plugin, so it allocates the NoteId; we wrap the raw id back.
        match self.send_command(HostCommand::NoteOn {
            channel: channel.as_index(),
            note,
            velocity,
            sample_offset,
            tuning_cents,
        })? {
            HostResponse::NoteStarted { note_id } => Ok(crate::midi::NoteId(note_id)),
            HostResponse::MidiQueueFull => Err(Error::MidiQueueFull),
            HostResponse::Error { message } => Err(Error::Other(format!("NoteOn: {message}"))),
            _ => Err(Error::Other("NoteOn: unexpected response".to_string())),
        }
    }

    fn note_off(&mut self, id: crate::midi::NoteId, sample_offset: i32) -> Result<()> {
        self.expect_success(
            HostCommand::NoteOff {
                note_id: id.raw(),
                sample_offset,
            },
            "NoteOff",
        )
    }

    fn send_note_expression(
        &mut self,
        id: crate::midi::NoteId,
        kind: crate::midi::NoteExpressionType,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SendNoteExpression {
                note_id: id.raw(),
                kind,
                value,
                sample_offset,
            },
            "SendNoteExpression",
        )
    }

    fn note_expressions(
        &self,
        bus: i32,
        channel: i16,
    ) -> Result<Vec<crate::midi::NoteExpressionInfo>> {
        match self.send_command(HostCommand::NoteExpressions { bus, channel })? {
            HostResponse::NoteExpressions { expressions } => Ok(expressions),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("NoteExpressions: {message}")))
            }
            _ => Err(Error::Other(
                "NoteExpressions: unexpected response".to_string(),
            )),
        }
    }

    fn select_program(&mut self, unit_id: i32, program_index: i32) -> Result<()> {
        self.expect_success(
            HostCommand::SelectProgram {
                unit_id,
                program_index,
            },
            "SelectProgram",
        )
    }

    fn get_units(&self) -> Result<Vec<crate::plugin::PluginUnit>> {
        match self.send_command(HostCommand::GetUnits)? {
            HostResponse::Units { units } => Ok(units),
            HostResponse::Error { message } => Err(Error::Other(format!("GetUnits: {message}"))),
            _ => Err(Error::Other("GetUnits: unexpected response".to_string())),
        }
    }

    fn selected_unit(&self) -> Result<Option<i32>> {
        match self.send_command(HostCommand::GetSelectedUnit)? {
            HostResponse::SelectedUnit { unit_id } => Ok(unit_id),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("GetSelectedUnit: {message}")))
            }
            _ => Err(Error::Other(
                "GetSelectedUnit: unexpected response".to_string(),
            )),
        }
    }

    fn select_unit(&mut self, unit_id: i32) -> Result<()> {
        self.expect_success(HostCommand::SelectUnit { unit_id }, "SelectUnit")
    }

    fn program_pitch_names(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Vec<crate::plugin::ProgramPitchName>> {
        match self.send_command(HostCommand::ProgramPitchNames {
            program_list_id,
            program_index,
        })? {
            HostResponse::ProgramPitchNames { names } => Ok(names),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("ProgramPitchNames: {message}")))
            }
            _ => Err(Error::Other(
                "ProgramPitchNames: unexpected response".to_string(),
            )),
        }
    }

    fn get_program_data(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Option<Vec<u8>>> {
        match self.send_command(HostCommand::GetProgramData {
            program_list_id,
            program_index,
        })? {
            HostResponse::OpaqueData { supported, data } => Ok(supported.then_some(data)),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("GetProgramData: {message}")))
            }
            _ => Err(Error::Other(
                "GetProgramData: unexpected response".to_string(),
            )),
        }
    }

    fn set_program_data(
        &mut self,
        program_list_id: i32,
        program_index: i32,
        data: &[u8],
    ) -> Result<()> {
        self.expect_success(
            HostCommand::SetProgramData {
                program_list_id,
                program_index,
                data: data.to_vec(),
            },
            "SetProgramData",
        )
    }

    fn get_unit_data(&self, unit_id: i32) -> Result<Option<Vec<u8>>> {
        match self.send_command(HostCommand::GetUnitData { unit_id })? {
            HostResponse::OpaqueData { supported, data } => Ok(supported.then_some(data)),
            HostResponse::Error { message } => Err(Error::Other(format!("GetUnitData: {message}"))),
            _ => Err(Error::Other("GetUnitData: unexpected response".to_string())),
        }
    }

    fn set_unit_data(&mut self, unit_id: i32, data: &[u8]) -> Result<()> {
        self.expect_success(
            HostCommand::SetUnitData {
                unit_id,
                data: data.to_vec(),
            },
            "SetUnitData",
        )
    }

    fn begin_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.expect_success(HostCommand::BeginHostEdit { parameter_id }, "BeginHostEdit")
    }

    fn end_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.expect_success(HostCommand::EndHostEdit { parameter_id }, "EndHostEdit")
    }

    fn send_midi_learn(&mut self, bus: i32, channel: i16, controller: u16) -> Result<()> {
        self.expect_success(
            HostCommand::SendMidiLearn {
                bus,
                channel,
                controller,
            },
            "SendMidiLearn",
        )
    }

    fn set_automation_state(&mut self, state: crate::plugin::AutomationState) -> Result<()> {
        self.expect_success(
            HostCommand::SetAutomationState { state },
            "SetAutomationState",
        )
    }

    fn remap_parameter_id(&self, old_plugin_uid: &str, old_param_id: u32) -> Result<Option<u32>> {
        if crate::internal::utils::parse_class_uid(old_plugin_uid).is_none() {
            return Err(Error::InvalidParameter(
                "plugin UID must contain exactly 32 hexadecimal characters".to_string(),
            ));
        }
        match self.send_command(HostCommand::RemapParameterId {
            old_plugin_uid: old_plugin_uid.to_string(),
            old_param_id,
        })? {
            HostResponse::RemappedParameter { id } => Ok(id),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("RemapParameterId: {message}")))
            }
            _ => Err(Error::Other(
                "RemapParameterId: unexpected response".to_string(),
            )),
        }
    }

    fn latency_samples(&self) -> u32 {
        self.poll(
            HostCommand::LatencySamples,
            "LatencySamples",
            |response| match response {
                HostResponse::LatencySamples { samples } => Some(samples),
                _ => None,
            },
        )
        .unwrap_or(0)
    }

    fn tail_samples(&self) -> u32 {
        self.poll(
            HostCommand::TailSamples,
            "TailSamples",
            |response| match response {
                HostResponse::TailSamples { samples } => Some(samples),
                _ => None,
            },
        )
        .unwrap_or(0)
    }

    fn midi_cc_to_parameter(&self, bus: i32, channel: i16, cc: u16) -> Option<u32> {
        // The inner `Option` is the plugin's own answer ("this controller is not mapped");
        // the outer one is whether the helper answered at all.
        self.poll(
            HostCommand::MidiCcToParameter { bus, channel, cc },
            "MidiCcToParameter",
            |response| match response {
                HostResponse::MidiParameterMapping { id } => Some(id),
                _ => None,
            },
        )
        .flatten()
    }

    fn start_processing(&mut self) -> Result<()> {
        self.expect_success(HostCommand::StartProcessing, "StartProcessing")?;
        self.is_processing = true;
        Ok(())
    }

    fn stop_processing(&mut self) -> Result<()> {
        self.expect_success(HostCommand::StopProcessing, "StopProcessing")?;
        self.is_processing = false;
        if let Ok(mut pending) = self.deferred_panic_generation.lock() {
            *pending = None;
        }
        Ok(())
    }

    fn reset_processing(&mut self) -> Result<()> {
        self.expect_success(HostCommand::ResetProcessing, "ResetProcessing")?;
        if let Ok(mut pending) = self.deferred_panic_generation.lock() {
            *pending = None;
        }
        Ok(())
    }

    fn reconfigure(&mut self, sample_rate: f64, block_size: usize) -> Result<()> {
        self.expect_success(
            HostCommand::Reconfigure {
                sample_rate,
                block_size: block_size as u32,
            },
            "Reconfigure",
        )?;
        // Track the new config so a post-crash reload uses it.
        self.sample_rate = sample_rate;
        self.block_size = block_size;
        Ok(())
    }

    fn set_process_mode(&mut self, mode: crate::plugin::ProcessMode) -> Result<()> {
        self.expect_success(HostCommand::SetProcessMode { mode }, "SetProcessMode")?;
        // Track the mode so a post-crash reload restores it.
        self.process_mode = mode;
        Ok(())
    }

    fn has_editor(&self) -> bool {
        self.info.has_gui
    }

    fn editor_capability(&self) -> crate::plugin::EditorCapability {
        if self.info.has_gui
            || self
                .has_open_editor
                .load(std::sync::atomic::Ordering::Acquire)
        {
            crate::plugin::EditorCapability::Supported
        } else {
            crate::plugin::EditorCapability::Unsupported
        }
    }

    fn capabilities(&self) -> Result<crate::plugin::PluginCapabilities> {
        Ok(crate::plugin::PluginCapabilities {
            hosting_mode: crate::plugin::HostingMode::OutOfProcess,
            controller_architecture: if self.info.has_gui {
                crate::plugin::ControllerArchitecture::SplitComponent
            } else {
                crate::plugin::ControllerArchitecture::ProcessorOnly
            },
            supports_independent_controller: false,
            has_connection_point: false,
            supports_control_link: false,
            sample_precision: crate::plugin::SamplePrecision::F32,
            supports_f32: true,
            supports_f64: false,
            supports_in_place_processing: false,
            editor_probe_policy: crate::plugin::EditorProbePolicy::ProbeOnLoad,
            editor_capability: self.editor_capability(),
            supports_units: false,
            supports_note_expression: false,
            supports_midi_mapping: false,
            supports_keyswitches: false,
            prefetchable_support: None,
            latency_samples: self.latency_samples(),
            tail_samples: self.tail_samples(),
        })
    }

    fn event_bus_layout(&self) -> Result<crate::audio::EventBusLayout> {
        let mut inputs = Vec::new();
        if self.info.has_midi_input {
            inputs.push(crate::audio::EventBusInfo {
                index: 0,
                name: "Event In".to_string(),
                channel_count: 16,
                bus_type: crate::audio::BusType::Main,
                flags: 0,
                active: true,
            });
        }
        let mut outputs = Vec::new();
        if self.info.has_midi_output {
            outputs.push(crate::audio::EventBusInfo {
                index: 0,
                name: "Event Out".to_string(),
                channel_count: 16,
                bus_type: crate::audio::BusType::Main,
                flags: 0,
                active: true,
            });
        }
        Ok(crate::audio::EventBusLayout { inputs, outputs })
    }

    fn live_info(&self) -> Option<PluginInfo> {
        Some(self.info.clone())
    }

    fn open_editor(&mut self, _parent: *mut std::ffi::c_void) -> Result<()> {
        let response = self.send_command(HostCommand::CreateGui)?;

        match response {
            // The helper owns the window and reports its real size.
            HostResponse::GuiCreated { width, height } => {
                if let Ok(mut size) = self.editor_size.lock() {
                    *size = Some((width, height));
                }
                self.editor_closed_by_user.store(false, Ordering::Release);
                self.has_open_editor.store(true, Ordering::Release);
                Ok(())
            }
            HostResponse::Success { .. } => {
                self.editor_closed_by_user.store(false, Ordering::Release);
                self.has_open_editor.store(true, Ordering::Release);
                Ok(())
            }
            HostResponse::Error { message } => {
                Err(Error::Other(format!("Failed to open editor: {}", message)))
            }
            _ => Err(Error::Other(
                "Unexpected response from CreateGui command".to_string(),
            )),
        }
    }

    fn close_editor(&mut self) -> Result<()> {
        if !self.has_open_editor.load(Ordering::Acquire) {
            return Ok(());
        }

        let response = self.send_command(HostCommand::CloseGui)?;

        match response {
            HostResponse::Success { .. } => {
                self.has_open_editor.store(false, Ordering::Release);
                self.editor_closed_by_user.store(false, Ordering::Release);
                if let Ok(mut size) = self.editor_size.lock() {
                    *size = None;
                }
                if let Ok(mut can) = self.editor_can_resize.lock() {
                    *can = None;
                }
                Ok(())
            }
            HostResponse::Error { message } => {
                Err(Error::Other(format!("Failed to close editor: {}", message)))
            }
            _ => Err(Error::Other(
                "Unexpected response from CloseGui command".to_string(),
            )),
        }
    }

    fn get_editor_size(&self) -> Result<(i32, i32)> {
        // The real size is learned when the helper creates or resizes the editor;
        // fall back to a sensible default before the GUI has been opened.
        let size = self.editor_size.lock().ok().and_then(|s| *s);
        Ok(size.unwrap_or((800, 600)))
    }

    fn is_editor_open(&self) -> bool {
        if !self.has_open_editor.load(Ordering::Acquire) {
            return false;
        }
        self.sync_gui_state(HostCommand::QueryGuiState)
            .map(|(is_open, _, _, _)| is_open)
            .unwrap_or_else(|| self.has_open_editor.load(Ordering::Acquire))
    }

    fn attached_editor_size(&self) -> Result<Option<(i32, i32)>> {
        if !self.has_open_editor.load(Ordering::Acquire) {
            return Ok(None);
        }
        if let Some((is_open, width, height, _)) = self.sync_gui_state(HostCommand::QueryGuiState) {
            return Ok(is_open.then_some((width, height)));
        }
        Ok(self.editor_size.lock().ok().and_then(|s| *s))
    }

    fn attached_editor_can_resize(&self) -> Option<bool> {
        if !self.has_open_editor.load(Ordering::Acquire) {
            return None;
        }
        if let Some((is_open, _, _, can_resize)) = self.sync_gui_state(HostCommand::QueryGuiState) {
            return is_open.then_some(can_resize);
        }
        self.editor_can_resize.lock().ok().and_then(|c| *c)
    }

    fn resize_editor(&mut self, width: i32, height: i32) -> Result<(i32, i32)> {
        if width <= 0 || height <= 0 {
            return Err(Error::InvalidParameter(
                "editor dimensions must be greater than zero".to_string(),
            ));
        }
        if !self.has_open_editor.load(Ordering::Acquire) {
            return Err(Error::Other("Plugin editor is not open".to_string()));
        }
        match self.send_command(HostCommand::ResizeGui { width, height })? {
            HostResponse::GuiResized { width, height } => {
                if let Ok(mut size) = self.editor_size.lock() {
                    *size = Some((width, height));
                }
                Ok((width, height))
            }
            HostResponse::Error { message } => Err(Error::Other(format!("ResizeGui: {message}"))),
            _ => Err(Error::Other("ResizeGui: unexpected response".to_string())),
        }
    }

    fn service_run_loop(&mut self) {
        if self.has_open_editor.load(Ordering::Acquire) {
            let _ = self.sync_gui_state(HostCommand::ServiceGui);
        }
    }

    fn get_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.poll(
            HostCommand::TakeParameterChanges,
            "TakeParameterChanges",
            |response| match response {
                HostResponse::ParameterChanges { changes } => Some(changes),
                _ => None,
            },
        )
        .unwrap_or_default()
    }

    fn take_parameter_edits(&mut self) -> Vec<crate::plugin::ParameterEdit> {
        // Pulled on demand across the boundary, like the value-change drain: the helper's
        // in-process plugin accumulates gestures from its editor and hands them back here.
        self.poll(
            HostCommand::TakeParameterEdits,
            "TakeParameterEdits",
            |response| match response {
                HostResponse::ParameterEdits { edits } => Some(edits),
                _ => None,
            },
        )
        .unwrap_or_default()
    }

    fn take_host_notifications(&mut self) -> Vec<crate::plugin::HostNotification> {
        self.poll(
            HostCommand::TakeHostNotifications,
            "TakeHostNotifications",
            |response| match response {
                HostResponse::HostNotifications { notifications } => Some(notifications),
                _ => None,
            },
        )
        .unwrap_or_default()
    }

    fn take_data_exchange_blocks(&mut self) -> Vec<crate::plugin::DataExchangeBlock> {
        self.poll(
            HostCommand::TakeDataExchangeBlocks,
            "TakeDataExchangeBlocks",
            |response| match response {
                HostResponse::DataExchangeBlocks { blocks } => Some(blocks),
                _ => None,
            },
        )
        .unwrap_or_default()
    }

    fn execute_context_menu_item(&mut self, menu_id: u64, item_id: u32) -> Result<()> {
        match self.send_command(HostCommand::ExecuteContextMenuItem { menu_id, item_id })? {
            HostResponse::Success { .. } => Ok(()),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("ExecuteContextMenuItem: {message}")))
            }
            _ => Err(Error::Other(
                "ExecuteContextMenuItem: unexpected response".to_string(),
            )),
        }
    }

    fn dismiss_context_menu(&mut self, menu_id: u64) -> Result<()> {
        match self.send_command(HostCommand::DismissContextMenu { menu_id })? {
            HostResponse::Success { .. } => Ok(()),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("DismissContextMenu: {message}")))
            }
            _ => Err(Error::Other(
                "DismissContextMenu: unexpected response".to_string(),
            )),
        }
    }

    fn take_restart_flags(&mut self) -> crate::plugin::RestartFlags {
        self.poll(
            HostCommand::TakeRestartFlags,
            "TakeRestartFlags",
            |response| match response {
                HostResponse::RestartFlags { bits } => {
                    Some(crate::plugin::RestartFlags::from_bits(bits))
                }
                _ => None,
            },
        )
        .unwrap_or_default()
    }

    fn service_host_requests(&mut self) -> Result<crate::plugin::RestartFlags> {
        match self.send_command(HostCommand::ServiceHostRequests)? {
            HostResponse::RestartFlags { bits } => Ok(crate::plugin::RestartFlags::from_bits(bits)),
            HostResponse::Error { message } => {
                Err(Error::Other(format!("ServiceHostRequests: {message}")))
            }
            _ => Err(Error::Other(
                "ServiceHostRequests: unexpected response".to_string(),
            )),
        }
    }

    fn save_state(&self) -> Result<Vec<u8>> {
        match self.send_command(HostCommand::SaveState)? {
            HostResponse::State { data } => Ok(data),
            HostResponse::Error { message } => Err(Error::Other(format!("SaveState: {message}"))),
            _ => Err(Error::Other("SaveState: unexpected response".to_string())),
        }
    }

    fn load_state_with_context(&mut self, data: &[u8], context: &StateContext) -> Result<()> {
        self.expect_success(
            HostCommand::LoadState {
                data: data.to_vec(),
                context: context.clone(),
            },
            "LoadState",
        )
    }

    fn take_output_events(&self) -> Vec<PluginEvent> {
        self.output_events
            .lock()
            .map(|mut o| o.drain(..).collect())
            .unwrap_or_default()
    }

    fn output_channel_count(&self) -> usize {
        self.output_channels
    }

    fn helper_pid(&self) -> Option<u32> {
        self.process.lock().ok().and_then(|p| p.helper_pid())
    }

    fn recovery_count(&self) -> u64 {
        self.recovery_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn recover(&mut self) -> Result<()> {
        self.recover_locked()
    }
}

impl IsolatedPluginImpl {
    /// Query or service the helper's GUI state and synchronize local cached editor fields
    /// (including user-initiated close via `WM_CLOSE` / `WM_DELETE_WINDOW` / macOS close).
    fn sync_gui_state(&self, command: HostCommand) -> Option<(bool, i32, i32, bool)> {
        match self.send_command_once(command) {
            Ok(HostResponse::GuiState {
                is_open,
                closed_by_user,
                width,
                height,
                can_resize,
            }) => {
                self.has_open_editor.store(is_open, Ordering::Release);
                self.editor_closed_by_user
                    .store(closed_by_user, Ordering::Release);
                if let Ok(mut size) = self.editor_size.lock() {
                    *size = is_open.then_some((width, height));
                }
                if let Ok(mut can) = self.editor_can_resize.lock() {
                    *can = is_open.then_some(can_resize);
                }
                Some((is_open, width, height, can_resize))
            }
            Err(Error::PluginCrashed | Error::PluginTimeout) => {
                self.has_open_editor.store(false, Ordering::Release);
                self.editor_closed_by_user.store(false, Ordering::Release);
                if let Ok(mut size) = self.editor_size.lock() {
                    *size = None;
                }
                if let Ok(mut can) = self.editor_can_resize.lock() {
                    *can = None;
                }
                Some((false, 0, 0, false))
            }
            _ => None,
        }
    }

    /// Respawn the helper and reload the plugin. Takes `&self` (it locks `self.process`
    /// internally and only reads immutable fields), so the auto-recover retry path in
    /// `send_command` — which has only `&self` — can call it too.
    ///
    /// The process mutex is held for the whole spawn + reload + state replay, so any other
    /// caller — including an audio callback in `process()` — blocks until the new helper is
    /// ready. See [`Self::send_command`].
    fn recover_locked(&self) -> Result<()> {
        let mut process = self
            .process
            .lock()
            .map_err(|e| Error::Other(format!("Failed to lock process: {}", e)))?;

        // Tear down any previous shared-memory realtime mapping before replacing the helper.
        #[cfg(feature = "process-isolation")]
        if let Ok(mut rt_slot) = self.realtime_host.lock() {
            if let Some(mut old_rt) = rt_slot.take() {
                old_rt.close();
            }
        }

        // Spawn a fresh helper with the exact same launch/timeout/stderr configuration and
        // reload the plugin from the original path + settings.
        let mut fresh = PluginHostProcess::with_config(self.helper_config.clone())
            .map_err(|e| Error::ProcessError(format!("Failed to respawn helper: {e}")))?;
        match fresh.send_command_typed(HostCommand::LoadPlugin {
            path: self.info.path.display().to_string(),
            sample_rate: self.sample_rate,
            block_size: self.block_size as u32,
            tempo: self.tempo,
            time_sig_numerator: self.time_sig_numerator,
            time_sig_denominator: self.time_sig_denominator,
            // Reload the exact class selected originally, not merely the bundle's first class.
            class_id: Some(self.info.uid.clone()),
        }) {
            Ok(HostResponse::PluginInfo { .. }) => {}
            Ok(HostResponse::Error { message }) => {
                return Err(Error::PluginLoadFailed(format!("reload failed: {message}")))
            }
            Ok(_) => return Err(Error::Other("unexpected response while reloading".into())),
            // The reload itself crashed the fresh helper — the plugin is unrecoverable.
            Err(error) => return Err(self.map_isolation_error(error)),
        }

        // Replay a single recovery command. Terminal helper failures always abort recovery so a
        // dead helper is never installed; `required` commands (like `StartProcessing`) also abort
        // on plugin-level `HostResponse::Error`.
        let replay = |fresh: &mut PluginHostProcess,
                      command: HostCommand,
                      what: &str,
                      required: bool|
         -> Result<()> {
            match fresh.send_command_typed(command) {
                Ok(HostResponse::Error { message }) if required => Err(Error::ProcessError(
                    format!("recovery {what} failed: {message}"),
                )),
                Ok(_) => Ok(()),
                Err(error) => Err(self.map_isolation_error(error)),
            }
        };

        // Re-apply a non-default process mode before (re)starting processing — the fresh
        // helper's plugin comes up in `Realtime`.
        if self.process_mode != crate::plugin::ProcessMode::Realtime {
            replay(
                &mut fresh,
                HostCommand::SetProcessMode {
                    mode: self.process_mode,
                },
                "SetProcessMode",
                false,
            )?;
        }

        // Re-apply custom speaker arrangements and bus activation overrides before starting
        // processing so the recovered helper matches the host's bus layout.
        if let Some((ref inputs, ref outputs)) = self.bus_arrangements {
            replay(
                &mut fresh,
                HostCommand::SetBusArrangements {
                    inputs: inputs.clone(),
                    outputs: outputs.clone(),
                },
                "SetBusArrangements",
                false,
            )?;
        }
        for &(media_type, direction, bus_index, active) in &self.bus_active_overrides {
            replay(
                &mut fresh,
                HostCommand::SetBusActive {
                    media_type,
                    direction,
                    bus_index,
                    active,
                },
                "SetBusActive",
                false,
            )?;
        }

        // Tempo and time signature travel with `LoadPlugin` above; the transport's playing
        // state does not, and a fresh plugin comes up playing.
        if !self.is_playing {
            replay(
                &mut fresh,
                HostCommand::SetPlaying { playing: false },
                "SetPlaying",
                false,
            )?;
        }

        // Replay full host-owned transport state (bar position, cycle bounds, recording/cycle
        // flags, explicit validity mask, negative preroll positions) when configured.
        if self.has_explicit_transport_state {
            replay(
                &mut fresh,
                HostCommand::SetTransportState {
                    state: self.transport_state,
                },
                "SetTransportState",
                false,
            )?;
        }

        // Restore processing state (parameter values are NOT replayed; see Plugin::recover).
        if self.is_processing {
            replay(
                &mut fresh,
                HostCommand::StartProcessing,
                "StartProcessing",
                true,
            )?;
        }

        // Re-establish shared-memory realtime audio transport bound to the new generation when
        // it was configured on the host.
        #[cfg(feature = "process-isolation")]
        let fresh_rt = self.realtime_ipc_config.and_then(|cfg| {
            Self::negotiate_realtime_transport(&mut fresh, cfg, self.realtime_ipc_deadline)
        });

        let fresh_generation = fresh.generation();
        *process = fresh;
        self.rt_faulted.store(false, Ordering::Release);

        #[cfg(feature = "process-isolation")]
        if let Ok(mut rt_slot) = self.realtime_host.lock() {
            *rt_slot = fresh_rt;
        }

        // Adopt the fresh helper's generation (guaranteed strictly newer than any prior fault
        // generation because both draw from `HelperGeneration::allocate()`), keeping
        // `self.generation()` synchronized with `process.generation()`.
        self.advance_generation_and_invalidate(Some(fresh_generation));
        self.midi_generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut pending) = self.deferred_panic_generation.lock() {
            *pending = None;
        }

        // Clear stale state belonging to the dead helper (output events and editor window).
        if let Ok(mut events) = self.output_events.lock() {
            events.clear();
        }
        self.has_open_editor.store(false, Ordering::Release);
        self.editor_closed_by_user.store(false, Ordering::Release);
        if let Ok(mut size) = self.editor_size.lock() {
            *size = None;
        }
        if let Ok(mut can) = self.editor_can_resize.lock() {
            *can = None;
        }

        self.recovery_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

// Ensure IsolatedPluginImpl is Send
unsafe impl Send for IsolatedPluginImpl {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::process_isolation::{
        PROCESS_ISOLATION_CAPABILITIES, PROCESS_ISOLATION_PROTOCOL_VERSION,
    };
    use std::path::PathBuf;

    /// Response deadline for the fake helper below.
    ///
    /// Deliberately far above the library's production default. The fake helper is a `/bin/sh`
    /// loop, so its turnaround is bounded by how soon the OS schedules another process — which
    /// on a machine running the suite alongside a build is nowhere near instant. These tests
    /// assert on *what* crossed the boundary, never on how quickly, so a deadline tight enough
    /// to be tripped by scheduling latency only makes them flaky. The deadline behaviour itself
    /// is covered by `process_isolation`'s own timeout test, which sets its own short one.
    const FAKE_HELPER_TIMEOUT: Duration = Duration::from_secs(120);

    /// A stand-in helper: logs every request it receives and answers each one, so a test can
    /// assert on exactly what the host sent across the boundary.
    struct FakeHelper {
        dir: PathBuf,
        script: PathBuf,
        log: PathBuf,
    }

    impl FakeHelper {
        fn new(name: &str) -> Self {
            Self::with_extra_cases(name, "")
        }

        fn with_extra_cases(name: &str, extra_cases: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "vst3_iso_{name}_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            let script = dir.join("fake-helper");
            let log = dir.join("requests.log");
            let hello_json = serde_json::to_string(&HostResponse::Hello {
                protocol_version: PROCESS_ISOLATION_PROTOCOL_VERSION,
                capabilities: PROCESS_ISOLATION_CAPABILITIES,
            })
            .expect("serialize hello");
            let body = format!(
                concat!(
                    "#!/bin/sh\n",
                    "while IFS= read -r line; do\n",
                    "  printf '%s\\n' \"$line\" >> '{log}'\n",
                    "  case \"$line\" in\n",
                    "    *Hello*) printf '%s\\n' '{hello}' ;;\n",
                    "{extra_cases}",
                    "    *LoadPlugin*) printf '%s\\n' '{{\"PluginInfo\":{{\"vendor\":\"v\",\"name\":\"n\",\"version\":\"1\",\"category\":\"\",\"uid\":\"u\",\"has_gui\":false,\"audio_inputs\":0,\"audio_outputs\":1,\"output_channels\":2,\"has_midi_input\":true,\"has_midi_output\":false}}}}' ;;\n",
                    "    *) printf '%s\\n' '{{\"Success\":{{\"message\":\"ok\"}}}}' ;;\n",
                    "  esac\n",
                    "done\n"
                ),
                log = log.display(),
                hello = hello_json,
                extra_cases = extra_cases,
            );
            crate::process_isolation::script_writes::write_executable(&script, &body);
            Self { dir, script, log }
        }

        fn requests(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeHelper {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn isolated(fake: &FakeHelper) -> IsolatedPluginImpl {
        isolated_with_recovery(fake, false, 0)
    }

    fn isolated_with_recovery(
        fake: &FakeHelper,
        auto_recover: bool,
        max_retries: u32,
    ) -> IsolatedPluginImpl {
        let config = HelperProcessConfig::sidecar(Some(fake.script.clone()), FAKE_HELPER_TIMEOUT);
        let process = PluginHostProcess::with_config(config.clone()).expect("spawn fake helper");
        let info = PluginInfo {
            path: PathBuf::from("/tmp/fake.vst3"),
            name: "n".to_string(),
            vendor: "v".to_string(),
            version: "1".to_string(),
            category: String::new(),
            uid: "u".to_string(),
            audio_inputs: 0,
            audio_outputs: 1,
            has_midi_input: true,
            has_midi_output: false,
            has_gui: false,
        };
        IsolatedPluginImpl::new(
            process,
            info,
            44100.0,
            512,
            120.0,
            4,
            4,
            2,
            config,
            auto_recover,
            max_retries,
        )
    }

    #[test]
    fn recovery_replays_the_current_transport_state_not_the_load_time_one() {
        let fake = FakeHelper::new("transport");
        let mut plugin = isolated(&fake);

        plugin.set_tempo(140.0).expect("set_tempo");
        plugin.set_time_signature(7, 8).expect("set_time_signature");
        plugin.set_playing(false).expect("set_playing");
        plugin.recover().expect("recover");

        let requests = fake.requests();
        let load_index = requests
            .iter()
            .rposition(|r| r.contains("LoadPlugin"))
            .expect("the reload sends LoadPlugin");
        let load = &requests[load_index];
        assert!(
            load.contains("\"tempo\":140.0"),
            "reload must carry the tempo set at runtime, got {load}"
        );
        assert!(
            load.contains("\"time_sig_numerator\":7")
                && load.contains("\"time_sig_denominator\":8"),
            "reload must carry the time signature set at runtime, got {load}"
        );
        assert!(
            requests[load_index..]
                .iter()
                .any(|r| r.contains("SetPlaying")),
            "a stopped transport must be replayed after the reload, got {requests:?}"
        );
    }

    /// An isolated plugin's `setState` must see the same stream attributes an in-process one
    /// would, so the restore context has to survive the boundary rather than defaulting to a
    /// project restore on the helper's side.
    #[test]
    fn a_state_restore_carries_its_context_across_the_boundary() {
        let fake = FakeHelper::new("state_context");
        let mut plugin = isolated(&fake);

        plugin
            .load_state_with_context(&[1, 2, 3], &StateContext::Project)
            .expect("project restore");
        plugin
            .load_state_with_context(
                &[1, 2, 3],
                &StateContext::preset_from_path("/Users/me/Presets/Big Lead.vstpreset"),
            )
            .expect("preset restore");
        plugin
            .load_state_with_context(&[1, 2, 3], &StateContext::preset())
            .expect("pathless preset restore");

        let loads: Vec<String> = fake
            .requests()
            .into_iter()
            .filter(|r| r.contains("LoadState"))
            .collect();
        assert_eq!(
            loads.len(),
            3,
            "expected three LoadState commands: {loads:?}"
        );
        assert!(
            loads[0].contains(r#""context":"Project""#),
            "a project restore must say so on the wire, got {}",
            loads[0]
        );
        assert!(
            loads[1].contains(r#""Preset""#)
                && loads[1].contains("/Users/me/Presets/Big Lead.vstpreset"),
            "a preset restore must carry its source path, got {}",
            loads[1]
        );
        assert!(
            loads[2].contains(r#""Preset""#) && loads[2].contains(r#""path":null"#),
            "a pathless preset restore must still say it is a preset, got {}",
            loads[2]
        );
    }

    /// The plain `load_state` entry point keeps meaning "session restore", so hosts that never
    /// heard of a restore context see exactly the behaviour they had before.
    #[test]
    fn a_context_free_state_restore_still_says_project() {
        let fake = FakeHelper::new("state_default");
        let mut plugin = isolated(&fake);

        plugin.load_state(&[9]).expect("load_state");

        let load = fake
            .requests()
            .into_iter()
            .find(|r| r.contains("LoadState"))
            .expect("a LoadState command");
        assert!(
            load.contains(r#""context":"Project""#),
            "load_state must default to a project restore, got {load}"
        );
    }

    #[test]
    fn recovery_replays_full_host_owned_transport_state_and_1_32_time_signature() {
        let fake = FakeHelper::new("full_transport");
        let mut plugin = isolated(&fake);

        let state = crate::transport::TransportState::new()
            .with_playing(true)
            .with_recording(true)
            .with_cycle_active(true)
            .with_project_time_samples(-1024)
            .with_project_time_music(Some(-0.5))
            .with_bar_position_music(Some(-4.0))
            .with_cycle(Some(
                crate::transport::TransportCycle::new(0.0, 8.0).unwrap(),
            ))
            .with_tempo(Some(138.0))
            .with_time_signature(Some(crate::transport::TimeSignature::new(7, 32).unwrap()));

        plugin
            .set_transport_state(state)
            .expect("set_transport_state");
        plugin.recover().expect("recover");

        let requests = fake.requests();
        let load_index = requests
            .iter()
            .rposition(|r| r.contains("LoadPlugin"))
            .expect("reload LoadPlugin");
        assert!(
            requests[load_index].contains("\"time_sig_numerator\":7")
                && requests[load_index].contains("\"time_sig_denominator\":32"),
            "LoadPlugin must preserve 7/32 time signature, got {}",
            requests[load_index]
        );
        let replayed = requests[load_index + 1..]
            .iter()
            .find(|r| r.contains("SetTransportState"))
            .expect("recovery must replay SetTransportState");
        assert!(
            replayed.contains("\"recording\":true")
                && replayed.contains("\"cycle_active\":true")
                && replayed.contains("\"bar_position_music\":-4.0")
                && replayed.contains("\"project_time_samples\":-1024"),
            "replayed SetTransportState missing host-owned fields: {replayed}"
        );
    }

    #[test]
    fn tuned_notes_and_reset_processing_marshal_across_isolation() {
        let fake = FakeHelper::new("tuned_and_reset");
        let mut plugin = isolated(&fake);

        plugin
            .send_midi_note_tuned_at(60, 100, crate::midi::MidiChannel::Ch3, -37.5, 24)
            .expect("send_midi_note_tuned_at");
        plugin.reset_processing().expect("reset_processing");

        let requests = fake.requests();
        let tuned = requests
            .iter()
            .find(|r| r.contains("SendMidiNoteTunedAt"))
            .expect("SendMidiNoteTunedAt crossed wire");
        assert!(
            tuned.contains("\"channel\":2")
                && tuned.contains("\"note\":60")
                && tuned.contains("\"velocity\":100")
                && tuned.contains("\"tuning_cents\":-37.5")
                && tuned.contains("\"sample_offset\":24"),
            "unexpected tuned note payload: {tuned}"
        );
        assert!(
            requests.iter().any(|r| r.contains("ResetProcessing")),
            "ResetProcessing must cross wire: {requests:?}"
        );
    }

    #[test]
    fn midi_queue_full_and_generation_invalidation_across_helper_recovery() {
        let fake = FakeHelper::with_extra_cases(
            "midi_queue_full",
            concat!(
                "    *MidiPanic*) printf '%s\\n' '\"MidiQueueFull\"' ;;\n",
                "    *NoteOn*) printf '%s\\n' '\"MidiQueueFull\"' ;;\n",
            ),
        );
        let mut plugin = isolated(&fake);

        let gen_before = plugin.midi_generation.load(Ordering::Acquire);
        assert!(matches!(plugin.midi_panic(), Err(Error::MidiQueueFull)));
        assert_eq!(
            *plugin.deferred_panic_generation.lock().unwrap(),
            Some(gen_before)
        );
        assert!(matches!(
            plugin.note_on_tuned(crate::midi::MidiChannel::Ch1, 60, 100, 12.5, 0),
            Err(Error::MidiQueueFull)
        ));

        // Helper recovery advances generation and clears stale deferred panic obligations.
        plugin.recover().expect("recover");
        let gen_after = plugin.midi_generation.load(Ordering::Acquire);
        assert_eq!(gen_after, gen_before + 1);
        assert_eq!(*plugin.deferred_panic_generation.lock().unwrap(), None);
    }

    /// Typed transient overload must stay separate from terminal helper failures: even with
    /// `auto_recover` enabled, overload must NOT respawn the helper or advance its generation,
    /// and subsequent commands continue using the same live helper instance.
    #[test]
    fn transient_overload_does_not_trigger_recovery_or_advance_generation() {
        let fake = FakeHelper::with_extra_cases(
            "transient_overload",
            "    *SetParameter*) printf '%s\\n' '{\"TransientOverload\":{\"message\":\"queue busy\",\"retry_after_ms\":10}}' ;;\n",
        );
        let mut plugin = isolated_with_recovery(&fake, true, 2);
        let initial_gen = plugin.generation();
        let initial_pid = plugin.helper_pid();

        let err = plugin
            .set_parameter(1, 0.5)
            .expect_err("transient overload must surface as an error");
        assert!(
            matches!(err, Error::ProcessError(ref msg) if msg.contains("Transient helper overload")),
            "expected ProcessError(Transient helper overload), got {err:?}"
        );
        assert_eq!(plugin.recovery_count(), 0, "must not respawn on overload");
        assert_eq!(
            plugin.generation(),
            initial_gen,
            "generation must not advance on non-terminal overload"
        );
        assert_eq!(
            plugin.helper_pid(),
            initial_pid,
            "helper pid must stay unchanged"
        );

        // Subsequent commands still work on the same live helper.
        plugin
            .set_tempo(128.0)
            .expect("helper must stay alive after transient overload");
        assert_eq!(plugin.recovery_count(), 0);
    }

    /// Deferred operations captured in an earlier helper generation must be invalidated across
    /// recovery/replacement and never replayed into the new helper; generation-pinned commands
    /// targeting the old generation must also be rejected.
    #[test]
    fn deferred_operations_and_stale_generation_commands_are_invalidated_across_recovery() {
        let fake = FakeHelper::new("deferred_invalidation");
        let mut plugin = isolated(&fake);
        let old_gen = plugin.generation();

        // Buffer a deferred command and a stale output event in the old generation.
        let deferred_gen = plugin
            .defer_command(HostCommand::SetParameter { id: 99, value: 0.9 })
            .expect("defer command");
        assert_eq!(deferred_gen, old_gen);
        plugin.output_events.lock().unwrap().push_back(
            MidiEvent::NoteOn {
                channel: crate::midi::MidiChannel::Ch1,
                note: 60,
                velocity: 100,
            }
            .into(),
        );

        // Recover to a replacement helper.
        plugin.recover().expect("recover");
        let new_gen = plugin.generation();
        assert!(
            new_gen > old_gen,
            "recovery must advance helper generation ({old_gen} -> {new_gen})"
        );
        assert!(
            plugin.take_output_events().is_empty(),
            "stale output events from the old helper must be cleared on recovery"
        );

        // Flushing deferred commands must replay zero stale operations into the new helper.
        assert_eq!(plugin.flush_deferred().expect("flush"), 0);
        assert!(
            fake.requests()
                .iter()
                .all(|req| !req.contains("SetParameter")),
            "stale deferred SetParameter must never reach the recovered helper: {:?}",
            fake.requests()
        );

        // Direct generation-pinned command for the old generation must be rejected cleanly.
        let stale_err = plugin
            .send_command_once_for_generation(
                old_gen,
                HostCommand::SetParameter { id: 77, value: 0.2 },
            )
            .expect_err("stale generation command must be rejected");
        assert!(
            matches!(stale_err, Error::ProcessError(ref msg) if msg.contains("Stale helper generation")),
            "expected stale generation error, got {stale_err:?}"
        );
        assert!(
            fake.requests().iter().all(|req| !req.contains("\"id\":77")),
            "rejected stale generation command must not be written to the new helper"
        );
    }

    /// Unsupported commands and malformed JSON replies fail deterministically without falsely
    /// classifying the live helper as crashed or triggering recovery loops.
    #[test]
    fn unsupported_command_and_malformed_reply_fail_deterministically_without_recovery() {
        let fake = FakeHelper::with_extra_cases(
            "unsupported_and_malformed",
            concat!(
                "    *CreateGui*) printf '%s\\n' '{\"UnsupportedCommand\":{\"command\":\"CreateGui\",\"message\":\"headless helper\"}}' ;;\n",
                "    *GetParameter*) printf '%s\\n' '{\"UnexpectedFutureReply\":{\"foo\":123}}' ;;\n",
            ),
        );
        let mut plugin = isolated_with_recovery(&fake, true, 2);
        let gen = plugin.generation();

        let unsupported = plugin
            .open_editor(std::ptr::null_mut())
            .expect_err("unsupported command must fail");
        assert!(
            unsupported
                .to_string()
                .contains("Unsupported helper command"),
            "unexpected error: {unsupported}"
        );
        assert_eq!(plugin.recovery_count(), 0);
        assert_eq!(plugin.generation(), gen);

        let malformed = plugin
            .get_parameter(0)
            .expect_err("malformed JSON object reply must fail immediately");
        assert!(
            malformed.to_string().contains("Malformed helper reply"),
            "unexpected error: {malformed}"
        );
        assert_eq!(plugin.recovery_count(), 0);
        assert_eq!(plugin.generation(), gen);

        // Helper is still alive and answers valid commands.
        plugin
            .set_tempo(110.0)
            .expect("helper stays alive after unsupported/malformed errors");
    }

    #[test]
    fn set_parameter_batch_marshals_in_single_ipc_roundtrip_and_propagates_errors() {
        use crate::parameters::ParameterChange;

        let fake = FakeHelper::with_extra_cases(
            "param_batch_roundtrip",
            "    *SetParameterBatch*999*) printf '%s\\n' '{\"Error\":{\"message\":\"parameter change queue full\"}}' ;;\n",
        );
        let mut plugin = isolated_with_recovery(&fake, false, 0);

        let batch = [
            ParameterChange::new(1, 0.25, 0),
            ParameterChange::new(2, 0.75, 16),
            ParameterChange::new(3, 1.0, 64),
        ];
        plugin
            .set_parameter_batch(&batch)
            .expect("batch IPC roundtrip");

        let batch_reqs: Vec<String> = fake
            .requests()
            .into_iter()
            .filter(|req| req.contains("SetParameterBatch"))
            .collect();
        assert_eq!(
            batch_reqs.len(),
            1,
            "batch must cross the IPC boundary in a single request: {batch_reqs:?}"
        );
        match serde_json::from_str::<HostCommand>(&batch_reqs[0])
            .expect("decode recorded SetParameterBatch")
        {
            HostCommand::SetParameterBatch { changes } => assert_eq!(changes, batch),
            other => panic!("unexpected command: {other:?}"),
        }

        // Helper overflow/rejection error propagates cleanly.
        let err = plugin
            .set_parameter_batch(&[ParameterChange::new(999, 0.5, 0)])
            .expect_err("helper error must propagate");
        assert!(
            err.to_string().contains("parameter change queue full"),
            "unexpected error: {err}"
        );
    }

    /// Isolated editor lifecycle: open, resize, attached size/can_resize queries, service_run_loop,
    /// and user-initiated window close signaling (`WM_CLOSE` / `WM_DELETE_WINDOW`).
    #[test]
    fn isolated_editor_lifecycle_resize_and_user_close_signaling() {
        let dir = std::env::temp_dir().join(format!(
            "vst3_iso_gui_state_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let closed_marker = dir.join("user_closed");

        let extra = format!(
            concat!(
                "    *CreateGui*) rm -f '{marker}'; printf '%s\\n' '{{\"GuiCreated\":{{\"width\":640,\"height\":480}}}}' ;;\n",
                "    *ResizeGui*) printf '%s\\n' '{{\"GuiResized\":{{\"width\":900,\"height\":600}}}}' ;;\n",
                "    *QueryGuiState*|*ServiceGui*)\n",
                "      if [ -f '{marker}' ]; then\n",
                "        printf '%s\\n' '{{\"GuiState\":{{\"is_open\":false,\"closed_by_user\":true,\"width\":0,\"height\":0,\"can_resize\":false}}}}'\n",
                "      else\n",
                "        printf '%s\\n' '{{\"GuiState\":{{\"is_open\":true,\"closed_by_user\":false,\"width\":900,\"height\":600,\"can_resize\":true}}}}'\n",
                "      fi ;;\n",
            ),
            marker = closed_marker.display()
        );
        let fake = FakeHelper::with_extra_cases("gui_lifecycle", &extra);
        let mut plugin = isolated(&fake);

        assert!(!plugin.is_editor_open());
        assert_eq!(plugin.attached_editor_size().unwrap(), None);
        assert_eq!(plugin.attached_editor_can_resize(), None);

        plugin
            .open_editor(std::ptr::null_mut())
            .expect("open_editor");
        assert!(plugin.is_editor_open());
        assert_eq!(plugin.attached_editor_can_resize(), Some(true));

        let resized = plugin.resize_editor(900, 600).expect("resize_editor");
        assert_eq!(resized, (900, 600));
        assert_eq!(plugin.attached_editor_size().unwrap(), Some((900, 600)));

        // Simulate the user clicking the OS close button (WM_CLOSE / WM_DELETE_WINDOW).
        std::fs::write(&closed_marker, b"1").expect("mark closed");
        plugin.service_run_loop();
        assert!(
            !plugin.is_editor_open(),
            "user-closed editor must report is_editor_open() == false"
        );
        assert!(plugin.editor_closed_by_user.load(Ordering::Acquire));
        assert_eq!(plugin.attached_editor_size().unwrap(), None);
        assert_eq!(plugin.attached_editor_can_resize(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When the helper refuses `AttachRealtimeTransport`, `enable_realtime_ipc` returns `Ok(false)`
    /// cleanly and audio processing falls back to the JSON pipe without error.
    #[cfg(feature = "process-isolation")]
    #[test]
    fn realtime_ipc_falls_back_cleanly_when_helper_declines_attach() {
        let fake = FakeHelper::with_extra_cases(
            "rt_fallback",
            concat!(
                "    *AttachRealtimeTransport*) printf '%s\\n' '{\"UnsupportedCommand\":{\"command\":\"AttachRealtimeTransport\",\"message\":\"disabled\"}}' ;;\n",
                "    *Process*) printf '%s\\n' '{\"AudioOutput\":{\"outputs\":[\"AACAPwAAgD8=\",\"AACAPwAAgD8=\"],\"output_events\":[]}}' ;;\n",
            ),
        );
        let mut plugin = isolated(&fake);
        let active = plugin
            .enable_realtime_ipc(
                crate::realtime_ipc::RealtimeTransportConfig::for_plugin(2, 2, 64),
                Duration::from_millis(50),
            )
            .expect("enable_realtime_ipc should fall back, not error");
        assert!(!active);
        assert!(!plugin.is_realtime_ipc_active());

        let mut buf = AudioBuffers::new(0, 2, 2, 48_000.0);
        plugin.process(&mut buf).expect("JSON fallback succeeds");
        assert_eq!(buf.outputs[0], vec![1.0, 1.0]);
    }

    #[test]
    fn recovery_keeps_generation_in_sync_and_replays_bus_state_and_checks_start_processing() {
        let marker_dir = std::env::temp_dir().join(format!(
            "vst3_iso_recover_marker_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&marker_dir);
        std::fs::create_dir_all(&marker_dir).expect("marker dir");
        let fail_start = marker_dir.join("fail_start");

        let extra = format!(
            concat!(
                "    *SetBusArrangements*) printf '%s\\n' '{{\"Success\":{{\"message\":\"ok\"}}}}' ;;\n",
                "    *BusArrangements*) printf '%s\\n' '{{\"BusArrangements\":{{\"arrangements\":{{\"inputs\":[3],\"outputs\":[3]}}}}}}' ;;\n",
                "    *StartProcessing*)\n",
                "      if [ -f '{fail_start}' ]; then\n",
                "        printf '%s\\n' '{{\"Error\":{{\"message\":\"boom on start\"}}}}'\n",
                "      else\n",
                "        printf '%s\\n' '{{\"Success\":{{\"message\":\"ok\"}}}}'\n",
                "      fi ;;\n",
                "    *StopProcessing*) exit 42 ;;\n",
            ),
            fail_start = fail_start.display(),
        );
        let fake = FakeHelper::with_extra_cases("recover_audit", &extra);
        let mut plugin = isolated(&fake);

        plugin
            .set_bus_arrangements(
                &[crate::audio::SpeakerArrangement::STEREO],
                &[crate::audio::SpeakerArrangement::STEREO],
            )
            .expect("set_bus_arrangements");
        plugin
            .set_bus_active(
                crate::audio::MediaType::Audio,
                crate::audio::BusDirection::Input,
                1,
                true,
            )
            .expect("set_bus_active");
        plugin.start_processing().expect("start_processing");

        // Crash the helper via StopProcessing (exits 42).
        let err = plugin.stop_processing().unwrap_err();
        assert!(matches!(err, Error::PluginCrashed));

        // Fail StartProcessing on the first recovery attempt -> recover() MUST return Err and
        // NOT install the helper or increment recovery_count.
        std::fs::write(&fail_start, b"1").expect("create marker");
        assert!(plugin.recover().is_err());
        assert_eq!(plugin.recovery_count(), 0);

        // Allow StartProcessing to succeed -> recover() succeeds, replays bus arrangements and
        // bus activation, and keeps plugin.generation() in sync with process.generation().
        std::fs::remove_file(&fail_start).expect("remove marker");
        plugin.recover().expect("recover succeeds");
        assert_eq!(plugin.recovery_count(), 1);

        let g = plugin.generation();
        assert_eq!(
            plugin
                .defer_command(HostCommand::GetParameter { id: 0 })
                .expect("defer_command"),
            g
        );
        assert!(plugin
            .send_command_once_for_generation(g, HostCommand::GetParameter { id: 0 })
            .is_ok());

        let requests = fake.requests();
        let last_load_idx = requests
            .iter()
            .rposition(|line| line.contains("LoadPlugin"))
            .expect("LoadPlugin logged");
        let after_load = &requests[last_load_idx + 1..];
        assert!(
            after_load.iter().any(|l| l.contains("SetBusArrangements"))
                && after_load.iter().any(|l| l.contains("SetBusActive")),
            "bus arrangements and activation must be replayed after LoadPlugin: {after_load:?}"
        );

        let _ = std::fs::remove_dir_all(&marker_dir);
    }
}
