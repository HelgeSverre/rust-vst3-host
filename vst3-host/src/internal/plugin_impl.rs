//! Internal VST3 plugin implementation

use crate::{
    audio::{
        AudioBuffers, AudioBusBuffer, AudioBusConfig, AudioBusInfo, AudioBusLayout,
        BusAudioBuffers, BusType as PublicBusType, EventBusInfo, EventBusLayout,
        PlanarAudioBuffers, PlanarInPlaceBuffers, PlanarInputBus, PlanarOutputBus,
        PluginBusTopology, SpeakerArrangement as PublicSpeakerArrangement,
    },
    error::{Error, Result},
    midi::{MidiChannel, MidiEvent, PluginEvent},
    parameters::{
        Parameter, ParameterChange, ParameterFeedbackSource, ParameterMirrorEntry,
        ParameterMirrorStats, MAX_PARAMETER_BATCH_SIZE,
    },
    plugin::{
        audio_layout_supports_in_place, decode_state_snapshot, encode_state_snapshot,
        validate_planar_buffers_against_iter, validate_planar_in_place_against_iter,
        ControllerArchitecture, EditorCapability, EditorProbePolicy, HostingMode,
        PluginCapabilities, PluginInfo, PluginInternal, PluginStateSnapshot, SamplePrecision,
        StateContext, StateSnapshot,
    },
};
use crossbeam_queue::ArrayQueue;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::{self, ThreadId};
use vst3::Steinberg::Vst::BusDirections_::*;
use vst3::Steinberg::Vst::Event_::EventTypes_::*;
use vst3::Steinberg::Vst::MediaTypes_::*;
use vst3::Steinberg::{
    IPlugView, IPlugViewContentScaleSupport, IPlugViewContentScaleSupportTrait, IPlugViewTrait,
};
use vst3::{ComPtr, ComWrapper, Interface, Steinberg::Vst::*, Steinberg::*};

#[cfg(target_os = "linux")]
use super::com_implementations::{
    clear_run_loop_owner, shutdown_run_loop, RunLoopOwner, RunLoopRegistry,
    MAX_RUN_LOOP_HANDLERS_PER_TICK, MAX_RUN_LOOP_TIMERS_PER_TICK,
};
pub(crate) use super::parameter_mirror::ParameterMirror;
use super::{
    com_implementations::{
        create_event_list, create_host_application, create_host_plug_frame,
        create_memory_stream_from_with_metadata, create_memory_stream_with_metadata,
        create_state_restore_stream, ComponentHandler, ConnectionPair, HostApplication,
        HostEventList, HostPlugFrame, ParameterChanges, RunLoopFdKind, StreamStateType,
        MAX_EDITOR_FEEDBACK, MAX_HOST_NOTIFICATIONS, MAX_QUEUED_EVENTS,
    },
    module_loader::{load_module, VstModule},
};

/// Cap on the buffered output MIDI a plugin emits, so a host that never polls can't grow it
/// forever. The buffer is pre-reserved to this size so steady-state pushes never reallocate.
const MAX_OUTPUT_MIDI: usize = 4096;

/// Cap on simultaneously tracked `note_on` ids (see `NoteReleaseTracker::active_notes`). Far
/// above any real polyphony, and bounds a caller that starts notes it never releases.
const MAX_TRACKED_NOTES: usize = 1024;

/// Total cap on simultaneously tracked release obligations (active `NoteId` voices + active
/// ordinary MIDI voices + deferred releases awaiting event-list capacity). Every accepted note-on
/// reserves one slot in this budget before mutating any state, so panic/release can never exceed
/// preallocated storage or drop a voice under overload.
const MAX_RELEASE_OBLIGATIONS: usize = 2048;

/// Cap on parameter changes queued for the next block (see `PluginImpl::pending_param_changes`).
/// The queue's only drain is `process()`, which returns early while the plugin isn't processing —
/// so a host whose stream keeps running after `stop_processing`, or one automating parameters
/// before playback starts, would otherwise grow it forever and then flood a single block with the
/// whole backlog. The sibling of `MAX_QUEUED_EVENTS` on the MIDI side: pre-reserved so the audio
/// path never reallocates, and changes past the cap are dropped (and counted).
const MAX_PENDING_PARAM_CHANGES: usize = MAX_PARAMETER_BATCH_SIZE;
const MIDI_CONTROLLER_COUNT: usize = ControllerNumbers_::kCtrlProgramChange as usize + 1;
const MIDI_CHANNEL_COUNT: usize = 16;
const MAX_PARSE_PARAMETER_UTF16: usize = 1024;

/// Cap on the event-input buses consulted when building the MIDI-mapping table. That table is
/// dense — `buses × MIDI_CHANNEL_COUNT × MIDI_CONTROLLER_COUNT` entries — so the bus count a
/// plugin reports is a multiplier on a host allocation and on a burst of controller COM calls.
/// One event input is the norm; 32 is far past any real plugin, and mirrors the `MAX_*` caps on
/// every other plugin-sized host buffer.
const MAX_MIDI_MAPPING_BUSES: usize = 32;

/// Cap on parameter values waiting to be mirrored into `IEditController` (see
/// `PluginImpl::deferred_controller_sync`). Bounded so a host that never services the plugin
/// cannot grow it; when full the oldest value is dropped, because the newest value for a
/// parameter is the one worth applying.
const MAX_DEFERRED_CONTROLLER_SYNC: usize = 4096;

#[derive(Default)]
struct MidiMappingCache {
    buses: usize,
    assignments: Vec<Option<u32>>,
    /// True when any MIDI 1 `(bus, channel, cc)` maps to more than one parameter (via
    /// `IMidiMapping2`) or outside the dense table bounds, requiring a scan of `mapped`.
    has_multi_midi1: bool,
    mapped: Vec<crate::midi::MidiControllerAssignment>,
    output: Vec<crate::midi::MidiControllerAssignment>,
}

/// Which controller-derived caches a `restartComponent` or host notification left stale.
///
/// Rebuilding either one is a burst of `IEditController` calls, which belong to the main-thread
/// domain — but notifications arrive on whichever thread the plugin chose. So an off-control
/// thread only records what went stale, in [`ControlShared`]'s word, and the next control-thread
/// entry point or a control link's [`ControlShared::take_cache_rebuild`] rebuilds.
#[derive(Default, Clone, Copy)]
struct DirtyCaches {
    midi_mapping: bool,
    program_change: bool,
}

const STALE_MIDI_MAPPING: u8 = 1;
const STALE_PROGRAM_CHANGE: u8 = 2;

impl DirtyCaches {
    const PROGRAM_CHANGE: Self = Self {
        midi_mapping: false,
        program_change: true,
    };
    const BOTH: Self = Self {
        midi_mapping: true,
        program_change: true,
    };

    fn from_bits(bits: u8) -> Self {
        Self {
            midi_mapping: bits & STALE_MIDI_MAPPING != 0,
            program_change: bits & STALE_PROGRAM_CHANGE != 0,
        }
    }

    fn bits(self) -> u8 {
        let midi_mapping = if self.midi_mapping {
            STALE_MIDI_MAPPING
        } else {
            0
        };
        let program_change = if self.program_change {
            STALE_PROGRAM_CHANGE
        } else {
            0
        };
        midi_mapping | program_change
    }

    /// The tables a `restartComponent` with `flags` leaves stale.
    fn from_restart(flags: crate::plugin::RestartFlags) -> Self {
        let bits = flags.bits();
        let params = bits
            & (RestartFlags_::kParamIDMappingChanged | RestartFlags_::kParamTitlesChanged)
            != 0;
        Self {
            midi_mapping: params || bits & RestartFlags_::kMidiCCAssignmentChanged != 0,
            program_change: params,
        }
    }
}

impl MidiMappingCache {
    fn index(&self, bus: i32, channel: i16, controller: u16) -> Option<usize> {
        let bus = usize::try_from(bus).ok()?;
        let channel = usize::try_from(channel).ok()?;
        let controller = usize::from(controller);
        (bus < self.buses && channel < MIDI_CHANNEL_COUNT && controller < MIDI_CONTROLLER_COUNT)
            .then_some((bus * MIDI_CHANNEL_COUNT + channel) * MIDI_CONTROLLER_COUNT + controller)
    }

    fn get(&self, bus: i32, channel: i16, controller: u16) -> Option<u32> {
        self.index(bus, channel, controller)
            .and_then(|index| self.assignments[index])
    }
}

/// How many event-input buses the MIDI-mapping table covers, given the count a plugin reports.
/// Negative counts read as none, and the total is capped at [`MAX_MIDI_MAPPING_BUSES`].
fn midi_mapping_bus_count(reported: i32) -> usize {
    (reported.max(0) as usize).min(MAX_MIDI_MAPPING_BUSES)
}

/// The generation each installed controller-derived table was built at, issued by
/// [`ControlShared::issue_generation`]. A table built off the lock is installed only over an
/// older one, so a rebuild that finished late never replaces a newer.
#[derive(Default)]
struct CacheGenerations {
    midi_mapping: u64,
    program_change: u64,
}

/// Controller-derived tables, either of which may be absent.
#[derive(Default)]
struct CacheTables {
    midi_mapping: Option<MidiMappingCache>,
    program_change: Option<Vec<ProgramChangeMapping>>,
}

/// The stale marks a rebuild clears when it is taken, carried from the take to the install.
/// Dropped before an install, by an early return or a failed `try_lock`, it marks its tables
/// stale again, so the next take rebuilds them instead of MIDI being routed by the old tables
/// until something else marks them.
struct RebuildMarks {
    shared: Arc<ControlShared>,
    wanted: DirtyCaches,
    installed: bool,
}

impl Drop for RebuildMarks {
    fn drop(&mut self) {
        if !self.installed {
            self.shared.mark_stale(self.wanted);
        }
    }
}

/// The stale tables of a plugin, taken under its lock by
/// [`crate::plugin::Plugin::take_cache_rebuild`] to be rebuilt without it by [`Self::build`].
/// Dropped unbuilt, it leaves the tables marked stale for the next take.
#[must_use = "the plugin keeps its old tables until a built rebuild is installed"]
pub struct CacheRebuild {
    marks: RebuildMarks,
    generation: u64,
    midi_buses: Option<usize>,
}

impl CacheRebuild {
    /// Build the tables this rebuild was taken for from the controller, without the `Plugin`:
    /// the MIDI map's `buses × 16 × 130` lookups and the program-change scan. On the thread that
    /// loaded the plugin only; anywhere else nothing is built, and the install leaves the tables
    /// stale. Takes the control link's controller lock, which the audio thread never takes.
    pub fn build(self) -> BuiltCaches {
        let mut tables = CacheTables::default();
        let shared = &self.marks.shared;
        if thread::current().id() == shared.control_thread {
            if let Some(_call_guard) = shared.enter_com_call() {
                let controller = shared
                    .controller
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let controller = controller.as_ref();
                if let Some(buses) = self.midi_buses {
                    tables.midi_mapping = Some(unsafe { build_midi_mapping(controller, buses) });
                }
                if self.marks.wanted.program_change {
                    tables.program_change = Some(unsafe { build_program_change(controller) });
                }
            }
        }
        BuiltCaches {
            marks: self.marks,
            generation: self.generation,
            tables,
        }
    }
}

/// Tables built by [`CacheRebuild::build`], for [`crate::plugin::Plugin::install_caches`].
/// Dropped uninstalled, they leave the tables marked stale for the next take.
#[must_use = "the plugin keeps its old tables until these are installed"]
pub struct BuiltCaches {
    marks: RebuildMarks,
    generation: u64,
    tables: CacheTables,
}

/// The tables an install replaced. Drop them after releasing the plugin's lock, so neither the
/// lock's holder nor the audio thread frees them.
#[derive(Default)]
pub struct ReplacedCaches {
    _tables: CacheTables,
}

impl From<BuiltCaches> for ReplacedCaches {
    /// Tables that were not installed: the plugin's stay marked stale.
    fn from(built: BuiltCaches) -> Self {
        Self {
            _tables: built.tables,
        }
    }
}

/// Look up every `(bus, channel, controller)` assignment the controller's MIDI mapping makes
/// for `buses` event inputs, preferring the 3.8 `IMidiMapping2` listing and falling back to
/// `IMidiMapping`. An empty table of that size when there is no mapping. Controller calls:
/// control thread only.
unsafe fn build_midi_mapping(
    controller: Option<&ComPtr<IEditController>>,
    buses: usize,
) -> MidiMappingCache {
    let mut cache = MidiMappingCache {
        buses,
        assignments: vec![None; buses * MIDI_CHANNEL_COUNT * MIDI_CONTROLLER_COUNT],
        has_multi_midi1: false,
        mapped: Vec::new(),
        output: Vec::new(),
    };
    let Some(controller) = controller else {
        return cache;
    };
    if let Some(mapped) = super::midi_mapping::assignments(controller, kInput) {
        for item in &mapped {
            if let crate::midi::MidiController::Midi1(cc) = item.controller {
                if let Some(index) = cache.index(item.bus, item.channel.as_index() as i16, cc) {
                    if let Some(slot) = cache.assignments.get_mut(index) {
                        if slot.is_some() {
                            cache.has_multi_midi1 = true;
                        }
                        *slot = Some(item.parameter_id);
                    }
                } else {
                    cache.has_multi_midi1 = true;
                }
            }
        }
        cache.mapped = mapped;
        cache.output = super::midi_mapping::assignments(controller, kOutput).unwrap_or_default();
        return cache;
    }
    let Some(mapping) = controller.cast::<IMidiMapping>() else {
        return cache;
    };
    unsafe {
        for bus in 0..buses {
            for channel in 0..MIDI_CHANNEL_COUNT {
                for controller in 0..MIDI_CONTROLLER_COUNT {
                    let mut id = 0;
                    if mapping.getMidiControllerAssignment(
                        bus as i32,
                        channel as i16,
                        controller as CtrlNumber,
                        &mut id,
                    ) == kResultOk
                    {
                        let index = (bus * MIDI_CHANNEL_COUNT + channel) * MIDI_CONTROLLER_COUNT
                            + controller;
                        cache.assignments[index] = Some(id);
                        if let Some(channel) = MidiChannel::from_index(channel as u8) {
                            cache.mapped.push(crate::midi::MidiControllerAssignment {
                                bus: bus as i32,
                                channel,
                                controller: crate::midi::MidiController::Midi1(controller as u16),
                                parameter_id: id,
                            });
                        }
                    }
                }
            }
        }
    }
    cache
}

/// Each unit's program-change parameter and its program count, from the controller's
/// `IUnitInfo`. Controller calls: control thread only.
unsafe fn build_program_change(
    controller: Option<&ComPtr<IEditController>>,
) -> Vec<ProgramChangeMapping> {
    let mut table = Vec::new();
    let Some(controller) = controller else {
        return table;
    };
    let Some(unit_info) = controller.cast::<IUnitInfo>() else {
        return table;
    };
    unsafe {
        let mut unit_lists = Vec::new();
        for index in 0..unit_info.getUnitCount() {
            let mut unit: UnitInfo = std::mem::zeroed();
            if unit_info.getUnitInfo(index, &mut unit) == kResultOk {
                unit_lists.push((unit.id, unit.programListId));
            }
        }
        let mut list_counts = Vec::new();
        for index in 0..unit_info.getProgramListCount() {
            let mut list: ProgramListInfo = std::mem::zeroed();
            if unit_info.getProgramListInfo(index, &mut list) == kResultOk {
                list_counts.push((list.id, list.programCount));
            }
        }
        for index in 0..controller.getParameterCount() {
            let mut parameter: ParameterInfo = std::mem::zeroed();
            if controller.getParameterInfo(index, &mut parameter) != kResultOk
                || parameter.flags & ParameterInfo_::ParameterFlags_::kIsProgramChange == 0
            {
                continue;
            }
            let Some((_, list_id)) = unit_lists
                .iter()
                .find(|(unit_id, _)| *unit_id == parameter.unitId)
            else {
                continue;
            };
            let Some((_, program_count)) = list_counts.iter().find(|(id, _)| id == list_id) else {
                continue;
            };
            if *program_count > 0 {
                table.push(ProgramChangeMapping {
                    unit_id: parameter.unitId,
                    param_id: parameter.id,
                    program_count: *program_count,
                });
            }
        }
    }
    table
}

/// Swap each table in `built` into its place where it is newer than what is there, and return what it
/// replaced, or the built table itself when it was not newer. A table that was wanted and not
/// built is marked stale again; a mark a restart left meanwhile is kept, so the installed table
/// is rebuilt once more. Swaps and atomics only, so it neither allocates, frees nor waits.
fn install_tables(
    midi_mapping: &mut MidiMappingCache,
    program_change: &mut Vec<ProgramChangeMapping>,
    generations: &mut CacheGenerations,
    mut built: BuiltCaches,
) -> ReplacedCaches {
    let mut replaced = CacheTables::default();
    let mut unbuilt = DirtyCaches::default();
    let wanted = built.marks.wanted;
    if wanted.midi_mapping {
        match built.tables.midi_mapping.take() {
            Some(table) if built.generation > generations.midi_mapping => {
                generations.midi_mapping = built.generation;
                replaced.midi_mapping = Some(std::mem::replace(midi_mapping, table));
            }
            Some(table) => replaced.midi_mapping = Some(table),
            None => unbuilt.midi_mapping = true,
        }
    }
    if wanted.program_change {
        match built.tables.program_change.take() {
            Some(table) if built.generation > generations.program_change => {
                generations.program_change = built.generation;
                replaced.program_change = Some(std::mem::replace(program_change, table));
            }
            Some(table) => replaced.program_change = Some(table),
            None => unbuilt.program_change = true,
        }
    }
    built.marks.installed = true;
    built.marks.shared.mark_stale(unbuilt);
    ReplacedCaches { _tables: replaced }
}

#[derive(Clone, Copy)]
struct ProgramChangeMapping {
    unit_id: i32,
    param_id: u32,
    program_count: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessingSampleSize {
    F32,
    F64,
}

impl ProcessingSampleSize {
    fn symbolic(self) -> i32 {
        match self {
            Self::F32 => SymbolicSampleSizes_::kSample32 as i32,
            Self::F64 => SymbolicSampleSizes_::kSample64 as i32,
        }
    }
}

#[derive(Default)]
struct BusActivationState {
    audio_inputs: Vec<bool>,
    audio_outputs: Vec<bool>,
    event_inputs: Vec<bool>,
    event_outputs: Vec<bool>,
}

/// Whether a bus starts active at load (see `PluginImpl::activate_default_buses`): flagged
/// `kDefaultActive`, or the first `kMain` bus in its media type and direction. `main_seen`
/// tracks that "first" across one direction's buses, in index order.
#[allow(clippy::unnecessary_cast)]
fn activates_at_load(bus_type: BusType, flags: u32, main_seen: &mut bool) -> bool {
    let first_main = bus_type == BusTypes_::kMain as BusType && !*main_seen;
    if bus_type == BusTypes_::kMain as BusType {
        *main_seen = true;
    }
    first_main || (flags & BusInfo_::BusFlags_::kDefaultActive as u32) != 0
}

/// Internal plugin implementation that handles all VST3 COM interactions
pub struct PluginImpl {
    // Core VST3 interfaces
    component: ComPtr<IComponent>,
    processor: ComPtr<IAudioProcessor>,
    controller: Option<ComPtr<IEditController>>,
    /// True when the component and controller are the same object (single-component
    /// plugin). Then `IComponent::setState` already restores the controller, and calling
    /// `setComponentState` on top of it would double-apply and corrupt parameters.
    single_component: bool,

    // Plugin metadata
    pub(crate) info: PluginInfo,
    pub(crate) compatibility: Vec<crate::discovery::ClassCompatibility>,

    // Transport survives buffer/layout reconfiguration.
    transport: crate::transport::TransportState,
    continuous_samples: i64,
    latency: u32,
    tail: u32,
    // Processing state
    is_active: bool,
    is_processing: bool,
    sample_rate: f64,
    block_size: usize,
    /// The configuration the plugin's last successful `setupProcessing` carried, so
    /// `start_processing` can tell a re-start (nothing to do) from a configuration change
    /// (which has to be applied while the component is inactive). `None` until the first setup.
    applied_setup: Option<AppliedSetup>,
    /// Real-time vs offline processing, baked into `ProcessSetup`/`process_data` at setup.
    process_mode: crate::plugin::ProcessMode,
    /// Optional VST3 3.7 declaration of exactly which ProcessContext fields the processor reads.
    /// `None` is the safe legacy path for older processors and advertises the historical context.
    process_context_requirements: Option<u32>,
    /// Current IPrefetchableSupport value, or `None` for pre-3.6 processors.
    prefetchable_support: Option<u32>,
    sample_size: ProcessingSampleSize,
    /// Whether `IAudioProcessor::canProcessSampleSize(kSample32)` succeeded at load.
    supports_f32: bool,
    /// Whether `IAudioProcessor::canProcessSampleSize(kSample64)` succeeded at load.
    supports_f64: bool,
    /// Editor probe policy configured for this plugin instance.
    editor_probe_policy: EditorProbePolicy,
    bus_activation: BusActivationState,
    /// Bounded, allocation-free release tracker for per-voice `NoteId` notes, ordinary MIDI
    /// voices (including duplicates on the same pitch), and deferred release/panic obligations.
    note_tracker: NoteReleaseTracker,

    // Controller-derived routing tables. Both are built outside process() and only read from
    // the callback; `restartComponent` merely records invalidation flags atomically.
    midi_mapping_cache: MidiMappingCache,
    program_change_cache: Vec<ProgramChangeMapping>,
    live_controllers: ArrayQueue<(MidiChannel, crate::midi::MidiController)>,
    cache_generations: CacheGenerations,
    // Set by `defer_cache_rebuilds`: a control-thread entry leaves stale tables for
    // `take_cache_rebuild` rather than rebuilding them under the caller's lock.
    defer_cache_rebuilds: bool,
    unit_cache: Mutex<Option<Vec<crate::plugin::PluginUnit>>>,

    // Host data structures
    process_data: Option<Box<HostProcessData>>,
    component_handler: Option<ComWrapper<ComponentHandler>>,
    connection: Option<ConnectionPair>,

    // Parameter changes queued by the host (set_parameter / automation) to be fed into the
    // processor's input parameter queue at the start of the next process() block. Serialized
    // with process() by the caller's &mut access, so a plain Vec (no lock) is sufficient.
    // Pre-reserved to MAX_PENDING_PARAM_CHANGES and capped there — see the constant.
    pending_param_changes: Vec<ParameterChange>,
    // How many parameter changes have been dropped because the queue was full. Reported in the
    // warning so a host sees a running total rather than one line per lost change.
    dropped_param_changes: u64,

    // Parameter edits the plugin's *own editor* reported via `IComponentHandler::performEdit`,
    // after `process()` has routed them into the processor's input queue. Drained by the host
    // via `get_parameter_changes()` to update its UI. Separate from the raw performEdit sink
    // (`component_handler.parameter_changes`) so feeding the DSP and updating the display are
    // not two consumers racing to drain the same buffer.
    gui_param_changes_for_host: Arc<Mutex<Vec<(u32, f64)>>>,
    // The editor's gesture log as `process` heard it, each with the frame of the caller's block
    // its value reached the processor at, for the host to drain after the block. Empty, and
    // never filled, until `capture_parameter_edits` reserves it; never grown past that.
    heard_edits: Vec<(i32, crate::plugin::ParameterEdit)>,
    // The processor's `inputParameterChanges`. Held here rather than in `HostProcessData` so
    // a pool `reserve_input_parameters` made, and its refusal count, outlive a reconfigure.
    input_param_changes: ComWrapper<ParameterChanges>,
    // The processor's `outputParameterChanges`. Held here rather than in the process data, which
    // is rebuilt on a reconfigure, so a pool `reserve_output_parameters` made, and its refusal
    // count, outlive a reconfigure.
    output_param_changes: ComWrapper<ParameterChanges>,
    // Parameter values that reached the processor queue from a thread that must not call
    // `IEditController` (the audio callback, via the playback handles), tagged with the active
    // restore revision so pre-restore writes are discarded after a state restore. Bounded,
    // lock-free and drop-oldest; the control-thread service paths drain it into
    // setParamNormalized so the plugin's own editor, get_parameter/format_parameter and saved
    // state track the DSP.
    deferred_controller_sync: Arc<ArrayQueue<(u32, f64, u64)>>,
    // What `Plugin::control_link` hands out: the controller, the queue above and the dirty flag,
    // for a control thread that does not hold the `Plugin`.
    control: Arc<ControlShared>,

    // Event handling
    input_events: ComWrapper<HostEventList>,
    output_events: ComWrapper<HostEventList>,
    // Holds a block's queued input events while `process` distributes them over the block's
    // chunks: each chunk is staged into `input_events` with only the events that fall inside it.
    // Pre-reserved to MAX_QUEUED_EVENTS (the input list's own cap), so splitting a block never
    // allocates on the audio thread.
    chunk_events: Vec<Option<PluginEvent>>,
    // MIDI the plugin has emitted (captured from output_events after each process block,
    // converted to MidiEvent), buffered for the host to poll. A lock-free bounded queue so the
    // audio thread can push without locking and a UI thread can drain concurrently; when full
    // the oldest event is dropped (bounded memory if the host never polls).
    output_events_owned: Arc<ArrayQueue<PluginEvent>>,

    // The plugin's view lives in `control.editor`, where a link reaches it without the `Plugin`.
    // Linux IRunLoop registrations from the plugin's editor (fd handlers +
    // timers), serviced on the host UI thread via `service_run_loop`.
    #[cfg(target_os = "linux")]
    run_loop: Arc<Mutex<RunLoopRegistry>>,

    // Plugin factory, held for the plugin's lifetime: WaveShell appears to use its factory in
    // `terminate()` without holding a reference of its own. Declared after the other plugin-side
    // COM references and before `_module`, so it is released last but while the module is loaded.
    // `Option` only so unit-test fixtures built from stub modules do not need a dummy factory;
    // every real `PluginImpl::load` stores `Some(factory)`.
    _factory: Option<ComPtr<IPluginFactory>>,

    // VST3 module handle (kept alive). Declared after every plugin-side COM reference above so
    // those are released while the module's vtables still exist, and before `_host_app` below.
    _module: Box<dyn VstModule>,

    // Host application context passed to initialize() — kept alive for the plugin's lifetime
    // because the plugin may retain a reference to it. It has to outlive `_module`: the SDK's
    // `CPluginFactory::setHostContext` parks this pointer in a module-global (`gPluginContext`)
    // without an addRef, and module teardown — static destructors, `DeinitModule` — still reads
    // it. Rust drops fields in declaration order, so this one is declared last.
    _host_app: ComWrapper<HostApplication>,

    // Thread which initialized the component/controller. Lifecycle-sensitive restart handling
    // and controller cache refresh must return to this thread.
    control_thread: ThreadId,
}

// Processing data structure
struct HostProcessData {
    process_data: ProcessData,
    sample_buffers: HostSampleBuffers,
    input_bus_buffers: Vec<AudioBusBuffers>,
    output_bus_buffers: Vec<AudioBusBuffers>,
    process_context: ProcessContext,
    process_context_requirements: Option<u32>,
    // Preallocated channel-pointer arrays, built once in prepare_buffers. The audio buffers'
    // addresses are stable after allocation, so process() reuses these instead of rebuilding
    // them every block — keeping the steady-state audio path allocation-free.
}

enum CallerAudioBuffers<'c, 'bus, 'a, 'b> {
    Flat(&'c mut AudioBuffers),
    Buses(&'c mut BusAudioBuffers),
    Planar(&'c mut PlanarAudioBuffers<'bus, 'a, 'b>),
    PlanarInPlace(&'c mut PlanarInPlaceBuffers<'bus, 'a, 'b>),
}

impl CallerAudioBuffers<'_, '_, '_, '_> {
    fn frame_count(&self, fallback: usize) -> usize {
        match self {
            Self::Flat(buffers) => buffers
                .outputs
                .iter()
                .chain(&buffers.inputs)
                .map(Vec::len)
                .next()
                .unwrap_or(fallback),
            Self::Buses(buffers) => buffers
                .outputs
                .iter()
                .chain(&buffers.inputs)
                .flat_map(|bus| &bus.channels)
                .map(Vec::len)
                .next()
                .unwrap_or(buffers.block_size),
            Self::Planar(buffers) => buffers.num_samples,
            Self::PlanarInPlace(buffers) => buffers.num_samples,
        }
    }
}

struct TypedSampleBuffers<T> {
    inputs: Vec<Vec<T>>,
    outputs: Vec<Vec<T>>,
    /// One block every channel of an inactive input bus points at, never written by the host.
    input_scratch: Vec<T>,
    /// One block every channel of an inactive output bus points at; what lands here is discarded.
    output_scratch: Vec<T>,
    input_channel_ptrs: SendChannelPtrs<T>,
    output_channel_ptrs: SendChannelPtrs<T>,
    /// Preallocated scratch pointer tables for zero-copy borrowed planar and in-place calls,
    /// keeping steady-state audio processing allocation-free while preserving `input_channel_ptrs`
    /// and `output_channel_ptrs` intact for restoration after every chunk.
    borrowed_input_ptrs: SendChannelPtrs<T>,
    borrowed_output_ptrs: SendChannelPtrs<T>,
}

/// RAII guard restoring `AudioBusBuffers::channelBuffers32` back to `HostSampleBuffers`'s
/// internal pointer tables after a zero-copy planar or in-place `IAudioProcessor::process` call.
///
/// Stores raw pointers rather than `&mut` references so no Rust mutable borrow aliases
/// `ProcessData::inputs` / `ProcessData::outputs` during the FFI call.
struct RestoreBusPointersGuard {
    input_buses: *mut AudioBusBuffers,
    input_bus_len: usize,
    output_buses: *mut AudioBusBuffers,
    output_bus_len: usize,
    samples: *mut HostSampleBuffers,
    restore_inputs: bool,
    restore_outputs: bool,
}

impl Drop for RestoreBusPointersGuard {
    fn drop(&mut self) {
        if !self.restore_inputs && !self.restore_outputs {
            return;
        }
        // SAFETY: The guard is created and dropped within a single `process_chunk` stack frame
        // while `HostProcessData` is exclusively borrowed, and after `self.processor.process`
        // has returned. The bus slices and `HostSampleBuffers` never reallocate during the call.
        unsafe {
            if let HostSampleBuffers::F32(samples) = &mut *self.samples {
                if self.restore_inputs && self.input_bus_len > 0 {
                    let buses =
                        std::slice::from_raw_parts_mut(self.input_buses, self.input_bus_len);
                    for (bus, pointers) in buses.iter_mut().zip(&mut samples.input_channel_ptrs.0) {
                        bus.__field0.channelBuffers32 = if pointers.is_empty() {
                            ptr::null_mut()
                        } else {
                            pointers.as_mut_ptr()
                        };
                    }
                }
                if self.restore_outputs && self.output_bus_len > 0 {
                    let buses =
                        std::slice::from_raw_parts_mut(self.output_buses, self.output_bus_len);
                    for (bus, pointers) in buses.iter_mut().zip(&mut samples.output_channel_ptrs.0)
                    {
                        bus.__field0.channelBuffers32 = if pointers.is_empty() {
                            ptr::null_mut()
                        } else {
                            pointers.as_mut_ptr()
                        };
                    }
                }
            }
        }
    }
}

enum HostSampleBuffers {
    F32(TypedSampleBuffers<f32>),
    F64(TypedSampleBuffers<f64>),
}

/// The processing configuration handed to the plugin by `setupProcessing`, cached so a
/// re-start can tell "nothing changed" (skip setup, the plugin still has it) from "the host
/// reconfigured me" (setup must be re-run, and only while the component is inactive).
#[derive(Debug, Clone, Copy, PartialEq)]
struct AppliedSetup {
    sample_rate: f64,
    block_size: usize,
    /// The VST3 `ProcessModes` value, not the safe enum — this is compared against what was
    /// actually written into `ProcessSetup`.
    process_mode: i32,
    symbolic_sample_size: i32,
}

/// Per-bus channel pointers into the (audio-thread-owned) audio buffers.
///
/// `Send` because the pointers are only ever dereferenced on the one thread that owns the
/// `HostProcessData` (and thus the buffers they point into); the `Plugin` is moved to that
/// thread as a unit. The raw pointers never escape to another thread.
struct SendChannelPtrs<T>(Vec<Vec<*mut T>>);
unsafe impl<T: Send> Send for SendChannelPtrs<T> {}

#[derive(Clone, Copy)]
struct SavedProcessAudioIo {
    num_inputs: i32,
    num_outputs: i32,
    inputs: *mut AudioBusBuffers,
    outputs: *mut AudioBusBuffers,
}

fn hide_audio_io_for_zero_sample(
    process_data: &mut ProcessData,
    frames: usize,
) -> Option<SavedProcessAudioIo> {
    if frames != 0 {
        return None;
    }
    let saved = SavedProcessAudioIo {
        num_inputs: process_data.numInputs,
        num_outputs: process_data.numOutputs,
        inputs: process_data.inputs,
        outputs: process_data.outputs,
    };
    process_data.numInputs = 0;
    process_data.numOutputs = 0;
    process_data.inputs = ptr::null_mut();
    process_data.outputs = ptr::null_mut();
    Some(saved)
}

fn restore_process_audio_io(process_data: &mut ProcessData, saved: Option<SavedProcessAudioIo>) {
    if let Some(saved) = saved {
        process_data.numInputs = saved.num_inputs;
        process_data.numOutputs = saved.num_outputs;
        process_data.inputs = saved.inputs;
        process_data.outputs = saved.outputs;
    }
}

/// Propose stereo for an empty main bus arrangement while keeping every other bus as advertised.
///
/// Some builds advertise an empty arrangement (`0`) for the main bus until the host proposes one.
/// Echoing `0` back to `setBusArrangements` can leave the bus with zero channels and a null
/// channel-pointer array.
fn propose_default_bus_arrangements(arrangements: &[crate::audio::SpeakerArrangement]) -> Vec<u64> {
    arrangements
        .iter()
        .enumerate()
        .map(|(index, arrangement)| {
            if index == 0 && arrangement.raw() == 0 {
                crate::audio::SpeakerArrangement::STEREO.raw()
            } else {
                arrangement.raw()
            }
        })
        .collect()
}

/// Ensure every active audio bus (or the main bus when no bus advertises channels) gets real
/// channel buffers rather than a null channel-pointer array.
fn fill_missing_bus_channels(label: &str, counts: &mut [i32], active: &[bool]) {
    let any_channels = counts.iter().any(|&count| count > 0);
    for (index, count) in counts.iter_mut().enumerate() {
        let is_active = active.get(index).copied().unwrap_or(false);
        if *count <= 0 && (is_active || (!any_channels && index == 0)) {
            log::warn!(
                "{label} bus {index} reports no channels; allocating stereo so the plugin \
                 gets valid buffers"
            );
            *count = 2;
        }
    }
}

fn build_typed_sample_buffers<T: Default + Clone>(
    block_size: usize,
    input_buses: &[AudioBusBuffers],
    input_active: &[bool],
    output_buses: &[AudioBusBuffers],
    output_active: &[bool],
) -> TypedSampleBuffers<T> {
    fn side<T: Default + Clone>(
        block_size: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) -> (Vec<Vec<T>>, Vec<T>, SendChannelPtrs<T>) {
        let channel_count: usize = buses
            .iter()
            .zip(active.iter().copied().chain(std::iter::repeat(false)))
            .filter(|(_, active)| *active)
            .map(|(bus, _)| bus.numChannels.max(0) as usize)
            .sum();
        let mut buffers = vec![vec![T::default(); block_size]; channel_count];
        let mut scratch = vec![T::default(); block_size];
        let mut next_channel = 0usize;
        let mut pointers = Vec::with_capacity(buses.len());
        for (index, bus) in buses.iter().enumerate() {
            let channels = bus.numChannels.max(0) as usize;
            let mut bus_pointers = Vec::with_capacity(channels);
            if active.get(index).copied().unwrap_or(false) {
                for _ in 0..channels {
                    bus_pointers.push(buffers[next_channel].as_mut_ptr());
                    next_channel += 1;
                }
            } else {
                // An inactive bus keeps its reported `numChannels` and gets a real address for
                // each channel, all one scratch block: a plugin may clear every bus it declares
                // whatever its activation (HALion 7 does, into a null address otherwise).
                bus_pointers.resize(channels, scratch.as_mut_ptr());
            }
            pointers.push(bus_pointers);
        }
        (buffers, scratch, SendChannelPtrs(pointers))
    }

    let (inputs, input_scratch, input_channel_ptrs) = side(block_size, input_buses, input_active);
    let (outputs, output_scratch, output_channel_ptrs) =
        side(block_size, output_buses, output_active);
    let borrowed_input_ptrs = SendChannelPtrs(input_channel_ptrs.0.clone());
    let borrowed_output_ptrs = SendChannelPtrs(output_channel_ptrs.0.clone());
    TypedSampleBuffers {
        inputs,
        outputs,
        input_scratch,
        output_scratch,
        input_channel_ptrs,
        output_channel_ptrs,
        borrowed_input_ptrs,
        borrowed_output_ptrs,
    }
}

impl HostSampleBuffers {
    fn input_channel_count(&self) -> usize {
        match self {
            Self::F32(samples) => samples.inputs.len(),
            Self::F64(samples) => samples.inputs.len(),
        }
    }

    fn output_channel_count(&self) -> usize {
        match self {
            Self::F32(samples) => samples.outputs.len(),
            Self::F64(samples) => samples.outputs.len(),
        }
    }

    fn copy_inputs_from(&mut self, inputs: &[Vec<f32>], frame_offset: usize, frames: usize) {
        match self {
            Self::F32(samples) => {
                for (index, destination) in samples.inputs.iter_mut().enumerate() {
                    let source = inputs.get(index);
                    let start = source
                        .map(|source| frame_offset.min(source.len()))
                        .unwrap_or(0);
                    let count = source
                        .map(|source| {
                            frames
                                .min(destination.len())
                                .min(source.len().saturating_sub(start))
                        })
                        .unwrap_or(0);
                    if let Some(source) = source {
                        destination[..count].copy_from_slice(&source[start..start + count]);
                    }
                    let end = frames.min(destination.len());
                    destination[count..end].fill(0.0);
                }
            }
            Self::F64(samples) => {
                for (index, destination) in samples.inputs.iter_mut().enumerate() {
                    let source = inputs.get(index);
                    let start = source
                        .map(|source| frame_offset.min(source.len()))
                        .unwrap_or(0);
                    let count = source
                        .map(|source| {
                            frames
                                .min(destination.len())
                                .min(source.len().saturating_sub(start))
                        })
                        .unwrap_or(0);
                    if let Some(source) = source {
                        for (to, from) in destination[..count]
                            .iter_mut()
                            .zip(&source[start..start + count])
                        {
                            *to = f64::from(*from);
                        }
                    }
                    let end = frames.min(destination.len());
                    destination[count..end].fill(0.0);
                }
            }
        }
    }

    fn copy_inputs_from_buses(
        &mut self,
        inputs: &[AudioBusBuffer],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_bus_inputs_to(
                &mut samples.inputs,
                inputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_bus_inputs_to(
                &mut samples.inputs,
                inputs,
                frame_offset,
                frames,
                buses,
                active,
                f64::from,
            ),
        }
    }

    fn clear_outputs(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        match self {
            Self::F32(samples) => {
                for channel in &mut samples.outputs {
                    let n = frames.min(channel.len());
                    channel[..n].fill(0.0);
                }
            }
            Self::F64(samples) => {
                for channel in &mut samples.outputs {
                    let n = frames.min(channel.len());
                    channel[..n].fill(0.0);
                }
            }
        }
    }

    fn update_input_silence_flags(
        &self,
        buses: &mut [AudioBusBuffers],
        active: &[bool],
        frames: usize,
    ) {
        match self {
            Self::F32(samples) => {
                update_bus_silence_flags(&samples.inputs, buses, active, frames, false)
            }
            Self::F64(samples) => {
                update_bus_silence_flags(&samples.inputs, buses, active, frames, false)
            }
        }
    }

    fn update_output_silence_flags(
        &self,
        buses: &mut [AudioBusBuffers],
        active: &[bool],
        frames: usize,
    ) {
        match self {
            Self::F32(samples) => {
                update_bus_silence_flags(&samples.outputs, buses, active, frames, true)
            }
            Self::F64(samples) => {
                update_bus_silence_flags(&samples.outputs, buses, active, frames, true)
            }
        }
    }

    fn copy_outputs_to(
        &self,
        outputs: &mut [Vec<f32>],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => {
                copy_bus_outputs_to(
                    &samples.outputs,
                    outputs,
                    frame_offset,
                    frames,
                    buses,
                    active,
                    |sample| sample,
                );
            }
            Self::F64(samples) => {
                copy_bus_outputs_to(
                    &samples.outputs,
                    outputs,
                    frame_offset,
                    frames,
                    buses,
                    active,
                    |sample| sample as f32,
                );
            }
        }
    }

    fn copy_inputs_from_planar(
        &mut self,
        inputs: &[PlanarInputBus<'_, '_>],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_planar_inputs_to(
                &mut samples.inputs,
                inputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_planar_inputs_to(
                &mut samples.inputs,
                inputs,
                frame_offset,
                frames,
                buses,
                active,
                f64::from,
            ),
        }
    }

    fn copy_inputs_from_planar_in_place(
        &mut self,
        in_place: &PlanarInPlaceBuffers<'_, '_, '_>,
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_planar_in_place_inputs_to(
                &mut samples.inputs,
                in_place,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_planar_in_place_inputs_to(
                &mut samples.inputs,
                in_place,
                frame_offset,
                frames,
                buses,
                active,
                f64::from,
            ),
        }
    }

    fn copy_outputs_to_planar(
        &self,
        outputs: &mut [PlanarOutputBus<'_, '_>],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_bus_outputs_to_planar(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_bus_outputs_to_planar(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample as f32,
            ),
        }
    }

    fn copy_outputs_to_planar_in_place(
        &self,
        outputs: &mut [crate::audio::PlanarInPlaceBus<'_, '_>],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_bus_outputs_to_planar_in_place(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_bus_outputs_to_planar_in_place(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample as f32,
            ),
        }
    }

    fn copy_outputs_to_buses(
        &self,
        outputs: &mut [AudioBusBuffer],
        frame_offset: usize,
        frames: usize,
        buses: &[AudioBusBuffers],
        active: &[bool],
    ) {
        match self {
            Self::F32(samples) => copy_bus_outputs_to_buses(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample,
            ),
            Self::F64(samples) => copy_bus_outputs_to_buses(
                &samples.outputs,
                outputs,
                frame_offset,
                frames,
                buses,
                active,
                |sample| sample as f32,
            ),
        }
    }
}

fn copy_planar_inputs_to<T: Copy + Default>(
    destinations: &mut [Vec<T>],
    inputs: &[PlanarInputBus<'_, '_>],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(f32) -> T,
) {
    let mut destination_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        if !active.get(bus_index).copied().unwrap_or(false) {
            continue;
        }
        let source_bus = inputs.get(bus_index);
        for channel in 0..bus.numChannels.max(0) as usize {
            let Some(destination) = destinations.get_mut(destination_index) else {
                return;
            };
            let source = source_bus.and_then(|bus| bus.channels.get(channel).copied());
            let start = source
                .map(|source| frame_offset.min(source.len()))
                .unwrap_or(0);
            let count = source
                .map(|source| {
                    frames
                        .min(destination.len())
                        .min(source.len().saturating_sub(start))
                })
                .unwrap_or(0);
            if let Some(source) = source {
                for (to, from) in destination[..count]
                    .iter_mut()
                    .zip(&source[start..start + count])
                {
                    *to = convert(*from);
                }
            }
            let clear_end = frames.min(destination.len());
            destination[count..clear_end].fill(T::default());
            destination_index += 1;
        }
    }
}

fn copy_planar_in_place_inputs_to<T: Copy + Default>(
    destinations: &mut [Vec<T>],
    in_place: &PlanarInPlaceBuffers<'_, '_, '_>,
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(f32) -> T,
) {
    let mut destination_index = 0usize;
    let in_place_count = in_place.buses.len();
    for (bus_index, bus) in buses.iter().enumerate() {
        if !active.get(bus_index).copied().unwrap_or(false) {
            continue;
        }
        for channel in 0..bus.numChannels.max(0) as usize {
            let Some(destination) = destinations.get_mut(destination_index) else {
                return;
            };
            let source: Option<&[f32]> = if bus_index < in_place_count {
                in_place.buses[bus_index]
                    .channels
                    .get(channel)
                    .map(|ch| &**ch)
            } else {
                in_place
                    .aux_inputs
                    .get(bus_index - in_place_count)
                    .and_then(|aux| aux.channels.get(channel).copied())
            };
            let start = source
                .map(|source| frame_offset.min(source.len()))
                .unwrap_or(0);
            let count = source
                .map(|source| {
                    frames
                        .min(destination.len())
                        .min(source.len().saturating_sub(start))
                })
                .unwrap_or(0);
            if let Some(source) = source {
                for (to, from) in destination[..count]
                    .iter_mut()
                    .zip(&source[start..start + count])
                {
                    *to = convert(*from);
                }
            }
            let clear_end = frames.min(destination.len());
            destination[count..clear_end].fill(T::default());
            destination_index += 1;
        }
    }
}

fn copy_bus_outputs_to_planar<T: Copy>(
    samples: &[Vec<T>],
    outputs: &mut [PlanarOutputBus<'_, '_>],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(T) -> f32,
) {
    let mut sample_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        let is_active = active.get(bus_index).copied().unwrap_or(false);
        let Some(destination_bus) = outputs.get_mut(bus_index) else {
            return;
        };
        if !is_active {
            for destination in destination_bus.channels.iter_mut() {
                let start = frame_offset.min(destination.len());
                let clear_count = frames.min(destination.len().saturating_sub(start));
                destination[start..start + clear_count].fill(0.0);
            }
            continue;
        }
        let channels = bus.numChannels.max(0) as usize;
        for channel in 0..channels {
            let Some(destination) = destination_bus.channels.get_mut(channel) else {
                return;
            };
            let start = frame_offset.min(destination.len());
            let clear_count = frames.min(destination.len().saturating_sub(start));
            let source = samples.get(sample_index + channel);
            let count = source
                .map(|source| clear_count.min(source.len()))
                .unwrap_or(0);
            if channel < 64 && bus.silenceFlags & (1u64 << channel) != 0 {
                destination[start..start + count].fill(0.0);
            } else if let Some(source) = source {
                for (to, from) in destination[start..start + count]
                    .iter_mut()
                    .zip(&source[..count])
                {
                    *to = convert(*from);
                }
            }
            destination[start + count..start + clear_count].fill(0.0);
        }
        sample_index += channels;
    }
}

fn copy_bus_outputs_to_planar_in_place<T: Copy>(
    samples: &[Vec<T>],
    outputs: &mut [crate::audio::PlanarInPlaceBus<'_, '_>],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(T) -> f32,
) {
    let mut sample_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        let is_active = active.get(bus_index).copied().unwrap_or(false);
        let Some(destination_bus) = outputs.get_mut(bus_index) else {
            return;
        };
        if !is_active {
            for destination in destination_bus.channels.iter_mut() {
                let start = frame_offset.min(destination.len());
                let clear_count = frames.min(destination.len().saturating_sub(start));
                destination[start..start + clear_count].fill(0.0);
            }
            continue;
        }
        let channels = bus.numChannels.max(0) as usize;
        for channel in 0..channels {
            let Some(destination) = destination_bus.channels.get_mut(channel) else {
                return;
            };
            let start = frame_offset.min(destination.len());
            let clear_count = frames.min(destination.len().saturating_sub(start));
            let source = samples.get(sample_index + channel);
            let count = source
                .map(|source| clear_count.min(source.len()))
                .unwrap_or(0);
            if channel < 64 && bus.silenceFlags & (1u64 << channel) != 0 {
                destination[start..start + count].fill(0.0);
            } else if let Some(source) = source {
                for (to, from) in destination[start..start + count]
                    .iter_mut()
                    .zip(&source[..count])
                {
                    *to = convert(*from);
                }
            }
            destination[start + count..start + clear_count].fill(0.0);
        }
        sample_index += channels;
    }
}

fn copy_bus_inputs_to<T: Copy + Default>(
    destinations: &mut [Vec<T>],
    inputs: &[AudioBusBuffer],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(f32) -> T,
) {
    let mut destination_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        if !active.get(bus_index).copied().unwrap_or(false) {
            continue;
        }
        let source_bus = inputs.get(bus_index);
        for channel in 0..bus.numChannels.max(0) as usize {
            let Some(destination) = destinations.get_mut(destination_index) else {
                return;
            };
            let source = source_bus.and_then(|bus| bus.channels.get(channel));
            let start = source
                .map(|source| frame_offset.min(source.len()))
                .unwrap_or(0);
            let count = source
                .map(|source| {
                    frames
                        .min(destination.len())
                        .min(source.len().saturating_sub(start))
                })
                .unwrap_or(0);
            if let Some(source) = source {
                for (to, from) in destination[..count]
                    .iter_mut()
                    .zip(&source[start..start + count])
                {
                    *to = convert(*from);
                }
            }
            let clear_end = frames.min(destination.len());
            destination[count..clear_end].fill(T::default());
            destination_index += 1;
        }
    }
}

fn copy_bus_outputs_to_buses<T: Copy>(
    samples: &[Vec<T>],
    outputs: &mut [AudioBusBuffer],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(T) -> f32,
) {
    let mut sample_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        let is_active = active.get(bus_index).copied().unwrap_or(false);
        let Some(destination_bus) = outputs.get_mut(bus_index) else {
            return;
        };
        for channel in 0..bus.numChannels.max(0) as usize {
            let Some(destination) = destination_bus.channels.get_mut(channel) else {
                return;
            };
            let start = frame_offset.min(destination.len());
            let clear_count = frames.min(destination.len().saturating_sub(start));
            if !is_active {
                destination[start..start + clear_count].fill(0.0);
                continue;
            }
            let source = samples.get(sample_index + channel);
            let count = source
                .map(|source| clear_count.min(source.len()))
                .unwrap_or(0);
            if channel < 64 && bus.silenceFlags & (1u64 << channel) != 0 {
                destination[start..start + count].fill(0.0);
            } else if let Some(source) = source {
                for (to, from) in destination[start..start + count]
                    .iter_mut()
                    .zip(&source[..count])
                {
                    *to = convert(*from);
                }
            }
            destination[start + count..start + clear_count].fill(0.0);
        }
        if is_active {
            sample_index += bus.numChannels.max(0) as usize;
        }
    }
}

fn channel_mask(channel_count: i32) -> u64 {
    match channel_count.max(0) as u32 {
        0 => 0,
        64.. => u64::MAX,
        count => (1u64 << count) - 1,
    }
}

fn update_bus_silence_flags<T: PartialEq + Default>(
    samples: &[Vec<T>],
    buses: &mut [AudioBusBuffers],
    active: &[bool],
    frames: usize,
    preserve_plugin_flags: bool,
) {
    let zero = T::default();
    let mut sample_index = 0usize;
    for (bus_index, bus) in buses.iter_mut().enumerate() {
        let channel_count = bus.numChannels.max(0) as usize;
        if !active.get(bus_index).copied().unwrap_or(false) {
            bus.silenceFlags = channel_mask(bus.numChannels);
            continue;
        }

        let mut computed = 0u64;
        for channel in 0..channel_count {
            if channel < 64 {
                if preserve_plugin_flags && (bus.silenceFlags & (1u64 << channel)) != 0 {
                    continue;
                }
                if samples
                    .get(sample_index + channel)
                    .is_none_or(|samples| samples.iter().take(frames).all(|sample| sample == &zero))
                {
                    computed |= 1u64 << channel;
                }
            }
        }
        bus.silenceFlags = if preserve_plugin_flags {
            (bus.silenceFlags | computed) & channel_mask(bus.numChannels)
        } else {
            computed
        };
        sample_index += channel_count;
    }
}

fn prepare_output_silence_flags(buses: &mut [AudioBusBuffers], active: &[bool]) {
    for (index, bus) in buses.iter_mut().enumerate() {
        bus.silenceFlags = if active.get(index).copied().unwrap_or(false) {
            0
        } else {
            channel_mask(bus.numChannels)
        };
    }
}

fn copy_bus_outputs_to<T: Copy>(
    samples: &[Vec<T>],
    outputs: &mut [Vec<f32>],
    frame_offset: usize,
    frames: usize,
    buses: &[AudioBusBuffers],
    active: &[bool],
    convert: impl Fn(T) -> f32,
) {
    let mut sample_index = 0usize;
    let mut destination_index = 0usize;
    for (bus_index, bus) in buses.iter().enumerate() {
        if !active.get(bus_index).copied().unwrap_or(false) {
            continue;
        }
        for channel in 0..bus.numChannels.max(0) as usize {
            let source = samples.get(sample_index + channel);
            let Some(destination) = outputs.get_mut(destination_index) else {
                return;
            };
            let start = frame_offset.min(destination.len());
            let count = source
                .map(|source| {
                    frames
                        .min(source.len())
                        .min(destination.len().saturating_sub(start))
                })
                .unwrap_or(0);
            if channel < 64 && bus.silenceFlags & (1u64 << channel) != 0 {
                destination[start..start + count].fill(0.0);
            } else if let Some(source) = source {
                for (to, from) in destination[start..start + count]
                    .iter_mut()
                    .zip(&source[..count])
                {
                    *to = convert(*from);
                }
            }
            let clear_end = frames.min(destination.len().saturating_sub(start));
            destination[start + count..start + clear_end].fill(0.0);
            destination_index += 1;
        }
        sample_index += bus.numChannels.max(0) as usize;
    }
    for destination in outputs.iter_mut().skip(destination_index) {
        let start = frame_offset.min(destination.len());
        let count = frames.min(destination.len().saturating_sub(start));
        destination[start..start + count].fill(0.0);
    }
}

fn view_rect_size(rect: &ViewRect) -> Result<(i32, i32)> {
    let width = rect
        .right
        .checked_sub(rect.left)
        .filter(|width| *width > 0)
        .ok_or_else(|| Error::Other("plugin editor returned an invalid width".to_string()))?;
    let height = rect
        .bottom
        .checked_sub(rect.top)
        .filter(|height| *height > 0)
        .ok_or_else(|| Error::Other("plugin editor returned an invalid height".to_string()))?;
    Ok((width, height))
}

/// The component's state and, unless `controller` is `None`, the controller's, each read by
/// `getState` into a memory stream. A single-component plugin passes no controller: its
/// controller is the component, whose blob would come twice.
unsafe fn read_state(
    component: &ComPtr<IComponent>,
    controller: Option<&ComPtr<IEditController>>,
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let component_stream = create_memory_stream_with_metadata(None, StreamStateType::Project);
    let component_ptr = component_stream
        .to_com_ptr::<IBStream>()
        .ok_or_else(|| Error::InterfaceError("Failed to create component state stream".into()))?;
    let result = component.getState(component_ptr.as_ptr());
    if result != kResultOk {
        return Err(Error::Other(format!(
            "Plugin does not provide state (getState: {result:#x})"
        )));
    }

    // A single-component plugin's "controller" is the component itself, so asking it for
    // its state returns the blob above a second time: the envelope would carry the same
    // bytes twice, the combined size cap would effectively halve, and `load_state` would
    // apply `setState` twice. `load_state` has the matching guard.
    let controller = if let Some(controller) = controller {
        let stream = create_memory_stream_with_metadata(None, StreamStateType::Project);
        let stream_ptr = stream.to_com_ptr::<IBStream>().ok_or_else(|| {
            Error::InterfaceError("Failed to create controller state stream".into())
        })?;
        let result = controller.getState(stream_ptr.as_ptr());
        if result == kResultOk {
            Some(stream.to_vec())
        } else if result == kNotImplemented || result == kResultFalse {
            None
        } else {
            return Err(Error::Other(format!(
                "Failed to save controller state (getState: {result:#x})"
            )));
        }
    } else {
        None
    };
    Ok((component_stream.to_vec(), controller))
}

/// Fit an open view to `width` x `height` as far as it allows, returning the size it took.
unsafe fn resize_view(view: &ComPtr<IPlugView>, width: i32, height: i32) -> Result<(i32, i32)> {
    if view.canResize() != kResultTrue {
        let mut current = ViewRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if view.getSize(&mut current) != kResultOk {
            return Err(Error::Other(
                "Plugin editor is fixed-size and its size could not be queried".to_string(),
            ));
        }
        return view_rect_size(&current);
    }

    let mut requested = ViewRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // The view constrains `requested` in place. `kResultFalse` means it left the rect
    // alone (nothing to constrain, or it wants a different size than asked for) — a
    // refusal to adapt, not a broken call — so take whatever rect it ended up with and
    // only reject result codes that mean the call itself failed.
    let constraint_result = view.checkSizeConstraint(&mut requested);
    let constrained = constraint_result == kResultOk
        || constraint_result == kResultTrue
        || constraint_result == kResultFalse
        || constraint_result == kNotImplemented;
    if !constrained {
        return Err(Error::Other(format!(
            "Plugin failed to check the editor size constraint: {constraint_result:#x}"
        )));
    }
    let accepted = view_rect_size(&requested)?;

    // The SDK calls onSize only when the size actually changes; re-sending the current
    // one makes VSTGUI-based editors rebuild their frame for nothing.
    let mut current = ViewRect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if view.getSize(&mut current) == kResultOk && view_rect_size(&current).ok() == Some(accepted) {
        return Ok(accepted);
    }

    let resize_result = view.onSize(&mut requested);
    if resize_result != kResultOk && resize_result != kResultTrue {
        return Err(Error::Other(format!(
            "Plugin rejected editor resize: {resize_result:#x}"
        )));
    }
    Ok(accepted)
}

/// Offer a content scale factor to an editor view.
///
/// `Ok(true)` means the view took the factor. `Ok(false)` means it declined — either it does not
/// implement `IPlugViewContentScaleSupport` at all, or it implements it and answered with a
/// non-success code. Declining is a normal answer, not a failure: JUCE editors implement the
/// interface and return `kResultFalse` on macOS, where the window server already scales the
/// backing store. Treating that as an error takes the editor away from every JUCE plugin, so it
/// never becomes one. Only a nonsensical *request* (non-finite or non-positive) is an error.
unsafe fn set_view_scale_factor(view: &ComPtr<IPlugView>, factor: f32) -> Result<bool> {
    if !factor.is_finite() || factor <= 0.0 {
        return Err(Error::Other(
            "editor scale factor must be finite and greater than zero".to_string(),
        ));
    }
    let Some(scale_support) = view.cast::<IPlugViewContentScaleSupport>() else {
        return Ok(false);
    };
    let result = scale_support.setContentScaleFactor(factor);
    let accepted = result == kResultOk || result == kResultTrue;
    if !accepted {
        log::debug!("plugin declined editor scale factor {factor}: {result:#x}");
    }
    Ok(accepted)
}

/// Fill `event` with the VST3 note event a MIDI note-on maps to, returning whether that message
/// *releases* the note rather than starting it.
///
/// MIDI uses a note-on with velocity 0 as an alias for note-off. VST3 has no running status and
/// no such alias, so the alias has to become a real `kNoteOffEvent`: a zero-velocity
/// `kNoteOnEvent` leaves the plugin holding the voice while the host's own note tracker counts
/// it as released, and `midi_panic` then has nothing left to release it with.
#[cfg_attr(not(test), allow(dead_code))]
fn write_midi_note_on(event: &mut Event, channel: MidiChannel, note: u8, velocity: u8) -> bool {
    if velocity == 0 {
        write_note_off_event(event, channel, note, 0);
        return true;
    }
    event.r#type = kNoteOnEvent as u16;
    event.__field0.noteOn.channel = channel.as_index() as i16;
    event.__field0.noteOn.pitch = note as i16;
    event.__field0.noteOn.tuning = 0.0;
    event.__field0.noteOn.velocity = velocity as f32 / 127.0;
    event.__field0.noteOn.length = 0;
    event.__field0.noteOn.noteId = -1;
    false
}

/// Fill `event` with a `kNoteOffEvent` for an ordinary (host-untracked) note.
#[cfg_attr(not(test), allow(dead_code))]
fn write_note_off_event(event: &mut Event, channel: MidiChannel, note: u8, velocity: u8) {
    event.r#type = kNoteOffEvent as u16;
    event.__field0.noteOff.channel = channel.as_index() as i16;
    event.__field0.noteOff.pitch = note as i16;
    event.__field0.noteOff.velocity = velocity as f32 / 127.0;
    event.__field0.noteOff.noteId = -1;
    event.__field0.noteOff.tuning = 0.0;
}

/// A live per-voice note started with [`Plugin::note_on`] or [`Plugin::note_on_tuned`].
#[derive(Debug, Clone, Copy, PartialEq)]
struct TrackedVoice {
    note_id: i32,
    channel: i16,
    pitch: i16,
    tuning_cents: f32,
}

/// A deferred note-off waiting for space in `HostEventList` (preserving FIFO release ordering).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingRelease {
    note_id: i32,
    channel: i16,
    pitch: i16,
    velocity: f32,
    tuning_cents: f32,
    sample_offset: i32,
}

fn make_note_on_plugin_event(
    channel: i16,
    pitch: i16,
    velocity: f32,
    note_id: i32,
    tuning: f32,
    sample_offset: i32,
) -> PluginEvent {
    PluginEvent {
        bus_index: 0,
        sample_offset,
        ppq_position: 0.0,
        flags: Event_::EventFlags_::kIsLive as u16,
        data: crate::midi::PluginEventData::NoteOn {
            channel,
            pitch,
            tuning,
            velocity,
            length: 0,
            note_id,
        },
    }
}

fn make_note_off_plugin_event(
    channel: i16,
    pitch: i16,
    velocity: f32,
    note_id: i32,
    tuning: f32,
    sample_offset: i32,
) -> PluginEvent {
    PluginEvent {
        bus_index: 0,
        sample_offset,
        ppq_position: 0.0,
        flags: Event_::EventFlags_::kIsLive as u16,
        data: crate::midi::PluginEventData::NoteOff {
            channel,
            pitch,
            velocity,
            note_id,
            tuning,
        },
    }
}

/// Bounded, allocation-free tracker guaranteeing every accepted note retains release-accounting
/// capacity and that deferred note-offs and panics preserve FIFO ordering across full queues.
struct NoteReleaseTracker {
    next_note_id: i32,
    active_notes: Vec<TrackedVoice>,
    ordinary_note_counts: [u16; MIDI_CHANNEL_COUNT * 128],
    ordinary_active_total: usize,
    pending_releases: std::collections::VecDeque<PendingRelease>,
    pending_panic_cc_reset: bool,
    max_tracked_notes: usize,
    max_release_obligations: usize,
}

impl NoteReleaseTracker {
    fn new() -> Self {
        Self::with_limits(MAX_TRACKED_NOTES, MAX_RELEASE_OBLIGATIONS)
    }

    fn with_limits(max_tracked_notes: usize, max_release_obligations: usize) -> Self {
        Self {
            next_note_id: 1,
            active_notes: Vec::with_capacity(max_tracked_notes),
            ordinary_note_counts: [0; MIDI_CHANNEL_COUNT * 128],
            ordinary_active_total: 0,
            pending_releases: std::collections::VecDeque::with_capacity(max_release_obligations),
            pending_panic_cc_reset: false,
            max_tracked_notes,
            max_release_obligations,
        }
    }

    fn total_obligations(&self) -> usize {
        self.active_notes.len() + self.ordinary_active_total + self.pending_releases.len()
    }

    fn pending_release_count(&self) -> usize {
        self.pending_releases.len()
    }

    fn clear(&mut self) {
        self.active_notes.clear();
        self.ordinary_note_counts.fill(0);
        self.ordinary_active_total = 0;
        self.pending_releases.clear();
        self.pending_panic_cc_reset = false;
    }

    /// Flush as many deferred note-offs as fit into `events`, preserving FIFO ordering.
    /// Returns `true` when `pending_releases` is completely drained.
    fn flush_releases(&mut self, events: &HostEventList) -> bool {
        while let Some(&front) = self.pending_releases.front() {
            let event = make_note_off_plugin_event(
                front.channel,
                front.pitch,
                front.velocity,
                front.note_id,
                front.tuning_cents,
                front.sample_offset,
            );
            if !events.add_event(event) {
                return false;
            }
            self.pending_releases.pop_front();
        }
        true
    }

    fn allocate_note_id(&self) -> i32 {
        let mut candidate = self.next_note_id.max(1);
        while self.active_notes.iter().any(|v| v.note_id == candidate)
            || self.pending_releases.iter().any(|r| r.note_id == candidate)
        {
            candidate = candidate.wrapping_add(1);
            if candidate <= 0 {
                candidate = 1;
            }
        }
        candidate
    }

    fn advance_next_note_id(id: i32) -> i32 {
        let next = id.wrapping_add(1);
        if next <= 0 {
            1
        } else {
            next
        }
    }

    fn send_ordinary_note_on(
        &mut self,
        events: &HostEventList,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<()> {
        if velocity == 0 {
            return self.send_ordinary_note_off(events, channel, note, 0, sample_offset);
        }
        if !self.flush_releases(events) || self.pending_panic_cc_reset {
            return Err(Error::MidiQueueFull);
        }
        let index = channel.as_index() as usize * 128 + note as usize;
        if self.total_obligations() >= self.max_release_obligations
            || self.ordinary_note_counts[index] == u16::MAX
        {
            return Err(Error::MidiQueueFull);
        }
        let event = make_note_on_plugin_event(
            channel.as_index() as i16,
            note as i16,
            f32::from(velocity) / 127.0,
            -1,
            tuning_cents,
            sample_offset.max(0),
        );
        if !events.add_event(event) {
            return Err(Error::MidiQueueFull);
        }
        self.ordinary_note_counts[index] += 1;
        self.ordinary_active_total += 1;
        Ok(())
    }

    fn send_ordinary_note_off(
        &mut self,
        events: &HostEventList,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        sample_offset: i32,
    ) -> Result<()> {
        let flushed = self.flush_releases(events);
        let index = channel.as_index() as usize * 128 + note as usize;
        let vel = f32::from(velocity) / 127.0;
        if flushed {
            let event = make_note_off_plugin_event(
                channel.as_index() as i16,
                note as i16,
                vel,
                -1,
                0.0,
                sample_offset.max(0),
            );
            if events.add_event(event) {
                if self.ordinary_note_counts[index] > 0 {
                    self.ordinary_note_counts[index] -= 1;
                    self.ordinary_active_total -= 1;
                }
                return Ok(());
            }
        }
        if self.ordinary_note_counts[index] > 0 {
            self.ordinary_note_counts[index] -= 1;
            self.ordinary_active_total -= 1;
            self.pending_releases.push_back(PendingRelease {
                note_id: -1,
                channel: channel.as_index() as i16,
                pitch: note as i16,
                velocity: vel,
                tuning_cents: 0.0,
                sample_offset: 0,
            });
            Ok(())
        } else if self.total_obligations() < self.max_release_obligations {
            self.pending_releases.push_back(PendingRelease {
                note_id: -1,
                channel: channel.as_index() as i16,
                pitch: note as i16,
                velocity: vel,
                tuning_cents: 0.0,
                sample_offset: 0,
            });
            Ok(())
        } else {
            Err(Error::MidiQueueFull)
        }
    }

    fn note_on_tuned(
        &mut self,
        events: &HostEventList,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        if !self.flush_releases(events) || self.pending_panic_cc_reset {
            return Err(Error::MidiQueueFull);
        }
        if self.active_notes.len() >= self.max_tracked_notes
            || self.total_obligations() >= self.max_release_obligations
        {
            return Err(Error::MidiQueueFull);
        }
        let id = self.allocate_note_id();
        let event = make_note_on_plugin_event(
            channel.as_index() as i16,
            note as i16,
            f32::from(velocity) / 127.0,
            id,
            tuning_cents,
            sample_offset.max(0),
        );
        if !events.add_event(event) {
            return Err(Error::MidiQueueFull);
        }
        self.next_note_id = Self::advance_next_note_id(id);
        self.active_notes.push(TrackedVoice {
            note_id: id,
            channel: channel.as_index() as i16,
            pitch: note as i16,
            tuning_cents,
        });
        Ok(crate::midi::NoteId(id))
    }

    fn note_off(
        &mut self,
        events: &HostEventList,
        id: crate::midi::NoteId,
        sample_offset: i32,
    ) -> Result<()> {
        let flushed = self.flush_releases(events);
        let pos = self.active_notes.iter().position(|v| v.note_id == id.0);
        if flushed {
            let (channel, pitch, tuning) = pos
                .map(|idx| {
                    let voice = self.active_notes[idx];
                    (voice.channel, voice.pitch, voice.tuning_cents)
                })
                .unwrap_or((0, 0, 0.0));
            let event =
                make_note_off_plugin_event(channel, pitch, 0.0, id.0, tuning, sample_offset.max(0));
            if events.add_event(event) {
                if let Some(idx) = pos {
                    self.active_notes.remove(idx);
                }
                return Ok(());
            }
        }
        if let Some(idx) = pos {
            let voice = self.active_notes.swap_remove(idx);
            self.pending_releases.push_back(PendingRelease {
                note_id: voice.note_id,
                channel: voice.channel,
                pitch: voice.pitch,
                velocity: 0.0,
                tuning_cents: voice.tuning_cents,
                sample_offset: 0,
            });
            Ok(())
        } else if self.pending_releases.iter().any(|r| r.note_id == id.0) {
            Ok(())
        } else if self.total_obligations() < self.max_release_obligations {
            self.pending_releases.push_back(PendingRelease {
                note_id: id.0,
                channel: 0,
                pitch: 0,
                velocity: 0.0,
                tuning_cents: 0.0,
                sample_offset: 0,
            });
            Ok(())
        } else {
            Err(Error::MidiQueueFull)
        }
    }

    /// Move every currently sounding voice into the bounded FIFO release backlog and attempt an
    /// immediate flush. Because every accepted note reserved a slot before mutation, this never
    /// allocates and never drops a voice. Retrying while `pending_releases` is non-empty is
    /// idempotent (does not duplicate already-moved voices).
    fn enqueue_panic_releases(&mut self, events: &HostEventList) -> bool {
        for voice in self.active_notes.drain(..) {
            self.pending_releases.push_back(PendingRelease {
                note_id: voice.note_id,
                channel: voice.channel,
                pitch: voice.pitch,
                velocity: 0.0,
                tuning_cents: voice.tuning_cents,
                sample_offset: 0,
            });
        }
        for index in 0..self.ordinary_note_counts.len() {
            let count = self.ordinary_note_counts[index];
            if count == 0 {
                continue;
            }
            let channel = (index / 128) as i16;
            let pitch = (index % 128) as i16;
            for _ in 0..count {
                self.pending_releases.push_back(PendingRelease {
                    note_id: -1,
                    channel,
                    pitch,
                    velocity: 0.0,
                    tuning_cents: 0.0,
                    sample_offset: 0,
                });
            }
            self.ordinary_note_counts[index] = 0;
        }
        self.ordinary_active_total = 0;
        self.pending_panic_cc_reset = true;
        self.flush_releases(events)
    }
}

impl PluginImpl {
    fn ensure_control_thread(&self, operation: &str) -> Result<()> {
        if thread::current().id() == self.control_thread {
            Ok(())
        } else {
            Err(Error::Other(format!(
                "{operation} must run on the plugin control thread"
            )))
        }
    }

    fn ensure_stream_size(&self, data: &[u8]) -> Result<()> {
        if data.len() <= super::com_implementations::MAX_STREAM_BYTES {
            Ok(())
        } else {
            Err(Error::Other(format!(
                "plugin data stream is too large ({} bytes, maximum {})",
                data.len(),
                super::com_implementations::MAX_STREAM_BYTES
            )))
        }
    }

    fn check_controller_result(result: tresult, operation: &str) -> Result<()> {
        if result == kResultOk || result == kResultTrue {
            Ok(())
        } else {
            Err(Error::Other(format!("{operation} failed: {result:#x}")))
        }
    }

    /// Synchronize the live `ProcessContext` from `self.transport` and `self.continuous_samples`.
    fn sync_process_context(&mut self) {
        if let Some(ref mut data) = self.process_data {
            apply_transport_state_to_context(
                &mut data.process_context,
                &self.transport,
                data.process_context_requirements,
                self.continuous_samples,
            );
        }
    }

    /// Configure the transport advertised to the plugin in the host `ProcessContext`.
    ///
    /// Call before processing starts (the values are baked into the context when
    /// `create_process_data` runs during `start_processing`). The musical playhead
    /// (`projectTimeMusic`) derives from `tempo` as the transport advances.
    pub fn set_transport(
        &mut self,
        tempo: f64,
        time_sig_numerator: i32,
        time_sig_denominator: i32,
    ) {
        self.transport.tempo = Some(tempo);
        self.transport.validity.tempo = true;
        self.transport.time_signature = Some(crate::transport::TimeSignature {
            numerator: time_sig_numerator,
            denominator: time_sig_denominator,
        });
        self.transport.validity.time_signature = true;
        self.sync_process_context();
    }

    /// Update the transport tempo for the **next** processed block, even while processing is
    /// active: the stored tempo (used to rebuild the context after a reconfigure) and the live
    /// `ProcessContext` both move, and the musical playhead derives from the new tempo.
    fn update_tempo(&mut self, bpm: f64) {
        self.transport.tempo = Some(bpm);
        self.transport.validity.tempo = true;
        self.sync_process_context();
    }

    /// Update the transport time signature for the **next** processed block, even while
    /// processing is active (stored fields plus the live `ProcessContext`).
    fn update_time_signature(&mut self, numerator: i32, denominator: i32) {
        self.transport.time_signature = Some(crate::transport::TimeSignature {
            numerator,
            denominator,
        });
        self.transport.validity.time_signature = true;
        self.sync_process_context();
    }

    /// Toggle the transport playing state (`kPlaying`) for the **next** processed block, even
    /// while processing is active (stored field plus the live `ProcessContext.state`).
    fn update_playing(&mut self, playing: bool) {
        self.transport.playing = playing;
        self.sync_process_context();
    }

    /// Flush deferred panic CC resets (123/120/121) as a whole batch into `pending_param_changes`.
    /// Returns `true` when no panic CC reset remains pending.
    fn flush_pending_panic_ccs(&mut self) -> bool {
        if !self.note_tracker.pending_panic_cc_reset {
            return true;
        }
        self.service_control_thread_caches();
        let needed = self
            .midi_mapping_cache
            .mapped
            .iter()
            .filter(|m| {
                m.bus == 0
                    && matches!(
                        m.controller,
                        crate::midi::MidiController::Midi1(123 | 120 | 121)
                    )
            })
            .count();
        if self.pending_param_changes.len().saturating_add(needed) > MAX_PENDING_PARAM_CHANGES {
            return false;
        }
        for channel in 0..MIDI_CHANNEL_COUNT {
            let Some(channel) = MidiChannel::from_index(channel as u8) else {
                continue;
            };
            for controller in [123u16, 120, 121] {
                let _ = self.queue_mapped_midi_controller(channel, controller, 0.0, 0);
            }
        }
        self.note_tracker.pending_panic_cc_reset = false;
        true
    }

    /// Apply the host-configured sample rate / block size before processing starts. Called at
    /// load so `setupProcessing` (which runs at `start_processing`) uses the builder's settings
    /// rather than the internal defaults.
    pub fn set_audio_config(&mut self, sample_rate: f64, block_size: usize) {
        self.sample_rate = sample_rate;
        self.block_size = block_size;
    }

    /// Get parameter changes the plugin's editor made (for the host to update its UI).
    ///
    /// Returns edits that `process()` has already routed into the processor's input queue, so
    /// the DSP and the host display stay in sync. (Before processing has started, falls back to
    /// the raw performEdit sink so edits aren't lost.)
    pub fn get_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.deliver_controller_feedback();
        let mut changes = self
            .control
            .param_mirror
            .drain_processor_output_for_legacy();
        // Both drains take the elements in place rather than `mem::take`-ing the `Vec`: taking it
        // would leave a zero-capacity buffer behind, so the next block's `append` would
        // reallocate — on the audio thread, for the stash.
        if let Ok(mut stash) = self.gui_param_changes_for_host.lock() {
            if !stash.is_empty() {
                changes.extend(stash.drain(..));
            }
        }
        // Not processing yet (process() hasn't run to move edits into the stash): drain the raw
        // performEdit sink directly so the host UI still reflects editor changes.
        if !self.is_processing {
            if let Some(ref handler) = self.component_handler {
                if let Ok(mut raw_changes) = handler.parameter_changes.lock() {
                    changes.extend(raw_changes.drain(..));
                }
            }
        }
        changes
    }

    fn set_processing_flag(&mut self, processing: bool) {
        self.is_processing = processing;
        self.control
            .is_processing
            .store(processing, Ordering::Release);
    }

    fn refresh_parameter_mirror_from_controller(&self) -> usize {
        if thread::current().id() != self.control_thread {
            return 0;
        }
        let Some(ref controller) = self.controller else {
            return 0;
        };
        let (refresh_rev, refresh_gen) = self.control.param_mirror.begin_refresh();
        let mut recorded = 0;
        unsafe {
            let count = controller.getParameterCount();
            for i in 0..count {
                let mut info: ParameterInfo = std::mem::zeroed();
                if controller.getParameterInfo(i, &mut info) == kResultOk {
                    let value = controller.getParamNormalized(info.id);
                    if value.is_finite()
                        && self.control.param_mirror.record_preset_refresh(
                            info.id,
                            value,
                            refresh_rev,
                            refresh_gen,
                        )
                    {
                        recorded += 1;
                    }
                }
            }
        }
        recorded
    }

    /// Push a value to the edit controller, tolerating the result codes real plugins return.
    ///
    /// The SDK's reference `EditController` answers `kResultTrue` on success and `kResultFalse`
    /// for an id it doesn't own, which makes the code look like a usable success signal — but
    /// shipping plugins don't honour it. Dexed (JUCE) returns `kResultFalse` for parameter ids
    /// 0/1/2 that it then applies correctly, so refusing to apply on a false would break
    /// automation on real plugins. Log it and carry on; `log` skips the formatting entirely when
    /// the level is disabled.
    fn apply_controller_parameter(&self, id: u32, value: f64) {
        if let Some(controller) = self.controller.as_ref() {
            set_controller_parameter(controller, id, value);
        }
    }

    /// Keep `IEditController` in step with a value queued for the processor.
    ///
    /// Controller calls belong to the main-thread domain, so a value arriving from the audio
    /// callback is parked in a bounded queue instead and applied by the next control-thread
    /// service call. The queue drops its oldest entry when full: the newest value for a
    /// parameter is the one worth showing.
    fn mirror_parameter_to_controller(&self, id: u32, value: f64) {
        if thread::current().id() == self.control_thread {
            self.apply_controller_parameter(id, value);
        } else {
            let rev = self.control.restore_revision();
            self.deferred_controller_sync.force_push((id, value, rev));
        }
    }

    /// Apply parameter values that were queued off the control thread to `IEditController`.
    /// A no-op anywhere but the control thread, so the audio path never reaches the controller.
    fn drain_deferred_controller_sync(&self) -> usize {
        if thread::current().id() != self.control_thread {
            return 0;
        }
        let Some(controller) = self.controller.as_ref() else {
            return 0;
        };
        let current_rev = self.control.restore_revision();
        let mut applied = 0;
        while let Some((id, value, rev)) = self.deferred_controller_sync.pop() {
            if rev < current_rev {
                self.control.param_mirror.count_stale_discard();
                continue;
            }
            set_controller_parameter(controller, id, value);
            applied += 1;
        }
        applied
    }

    /// Deliver both deferred audio-thread parameter updates and staged processor
    /// `outputParameterChanges` feedback to `IEditController` on the control thread.
    fn deliver_controller_feedback(&self) -> usize {
        if thread::current().id() != self.control_thread {
            return 0;
        }
        let Some(controller) = self.controller.as_ref() else {
            return 0;
        };
        let mut applied = self.drain_deferred_controller_sync();
        let current_rev = self.control.restore_revision();
        self.control
            .param_mirror
            .drain_processor_output_for_controller(current_rev, |id, value| {
                set_controller_parameter(controller, id, value);
                applied += 1;
            });
        applied
    }

    /// Rebuild whichever controller-derived caches were marked stale off the control thread,
    /// and apply parameter values queued for the controller from the same place. A no-op
    /// anywhere but the control thread; both halves are `IEditController` traffic.
    fn service_control_thread_caches(&mut self) {
        if thread::current().id() != self.control_thread {
            return;
        }
        self.adopt_stale_units();
        self.drain_deferred_controller_sync();
        if self.defer_cache_rebuilds {
            return;
        }
        let stale = self.control.take_stale();
        if stale.midi_mapping {
            self.refresh_midi_mapping_cache();
        }
        if stale.program_change {
            self.refresh_program_change_cache();
        }
    }

    /// Take the mark a drain of the host requests left when it passed one that invalidates the
    /// unit cache, and forget the units; the drain marked the program-change table stale itself.
    /// Control thread.
    fn adopt_stale_units(&mut self) {
        if self.control.take_units_stale() {
            *self
                .unit_cache
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = None;
        }
    }

    /// A call on the control thread left `stale` out of date: rebuild them here, or, after
    /// `defer_cache_rebuilds`, mark them for `take_cache_rebuild`, so the caller's lock is not
    /// held across the controller calls. Until then MIDI is routed by the old tables.
    fn controller_tables_changed(&mut self, stale: DirtyCaches) {
        if self.defer_cache_rebuilds {
            self.control.mark_stale(stale);
            return;
        }
        if stale.midi_mapping {
            self.refresh_midi_mapping_cache();
        }
        if stale.program_change {
            self.refresh_program_change_cache();
        }
    }

    fn refresh_midi_mapping_cache(&mut self) {
        let buses = unsafe {
            midi_mapping_bus_count(self.component.getBusCount(kEvent as i32, kInput as i32))
        };
        self.midi_mapping_cache = unsafe { build_midi_mapping(self.controller.as_ref(), buses) };
        self.cache_generations.midi_mapping = self.control.issue_generation();
    }

    fn refresh_program_change_cache(&mut self) {
        self.program_change_cache = unsafe { build_program_change(self.controller.as_ref()) };
        self.cache_generations.program_change = self.control.issue_generation();
    }

    /// Take the stale tables for a rebuild off the caller's lock, forgetting first the units a
    /// host-request drain left stale. `None` when nothing is stale or off the control thread.
    fn take_stale_tables(&mut self) -> Option<CacheRebuild> {
        if thread::current().id() != self.control_thread {
            return None;
        }
        self.adopt_stale_units();
        self.control.take_cache_rebuild()
    }

    /// Install tables a rebuild of this plugin built; see `install_tables`. Tables built for
    /// another plugin are handed back, and that plugin's stay marked stale.
    fn install_built_tables(&mut self, built: BuiltCaches) -> ReplacedCaches {
        if !Arc::ptr_eq(&built.marks.shared, &self.control) {
            return built.into();
        }
        install_tables(
            &mut self.midi_mapping_cache,
            &mut self.program_change_cache,
            &mut self.cache_generations,
            built,
        )
    }

    fn cached_program_change(&self, unit_id: i32) -> Option<ProgramChangeMapping> {
        self.program_change_cache
            .iter()
            .copied()
            .find(|mapping| mapping.unit_id == unit_id)
    }

    /// Load a VST3 plugin with explicit component↔controller connection and editor-probing
    /// policies.
    pub fn load_with_options(
        path: &std::path::Path,
        requested_class_id: Option<&str>,
        connection_policy: crate::host::ConnectionPolicy,
        editor_probe_policy: EditorProbePolicy,
    ) -> Result<Self> {
        let requested_class_id = requested_class_id
            .map(|requested| -> Result<String> {
                crate::internal::utils::parse_class_uid(requested).ok_or_else(|| {
                    Error::PluginLoadFailed(
                        "class id must be exactly 32 hexadecimal characters".to_string(),
                    )
                })?;
                Ok(requested.to_ascii_uppercase())
            })
            .transpose()?;
        // A file is authoritative. The runtime compatibility class is queried only when the
        // bundle has no moduleinfo.json.
        let module_info = crate::internal::module_info::read(path)?;

        // Load the VST3 module using platform-specific loader.
        log::info!("=== PLUGIN LOADING START ===");
        log::info!("Loading plugin from: {}", path.display());
        log::debug!("Step 1: Loading VST3 module...");
        let module = load_module(path)?;
        log::debug!("VST3 module loaded successfully");

        Self::load_from_module(
            path,
            module,
            requested_class_id.as_deref(),
            module_info.as_ref(),
            connection_policy,
            editor_probe_policy,
        )
    }

    fn load_from_module(
        path: &std::path::Path,
        module: Box<dyn VstModule>,
        requested_class_id: Option<&str>,
        module_info: Option<&crate::discovery::ModuleInfo>,
        connection_policy: crate::host::ConnectionPolicy,
        editor_probe_policy: EditorProbePolicy,
    ) -> Result<Self> {
        unsafe {
            // `module` is owned in this frame and moved into `PluginImpl::_module` last:
            // everything below lives in the module's address space, and the COM teardown
            // (whether via `InitializedComponent` or `Drop for PluginImpl`) must complete before
            // the module unmaps.

            // Get factory from module
            log::debug!("Step 2: Getting factory from module...");
            let factory_ptr = module.get_factory()?;
            log::debug!("Factory obtained, ptr: {:?}", factory_ptr);
            if factory_ptr.is_null() {
                return Err(Error::PluginLoadFailed(
                    "GetPluginFactory returned null".to_string(),
                ));
            }

            log::debug!("Step 3: Wrapping factory in ComPtr...");
            let factory = ComPtr::<IPluginFactory>::from_raw(factory_ptr).ok_or_else(|| {
                Error::PluginLoadFailed("Failed to create factory ComPtr".to_string())
            })?;
            log::debug!("Factory wrapped successfully");

            // `module.get_factory()` already configures `IPluginFactory3::setHostContext` with the
            // module lease's shared host context (retained until after final module exit), so we
            // keep `host_app` scoped to this instance's component/controller and data exchange
            // without overwriting the module-global factory context.
            let host_app = create_host_application();
            #[cfg(target_os = "linux")]
            let run_loop = host_app.run_loop();
            let host_ctx = host_app.to_com_ptr::<IHostApplication>();
            let context = host_ctx
                .as_ref()
                .map(|p| p.as_ptr() as *mut FUnknown)
                .unwrap_or(ptr::null_mut());
            // Some(empty) is authoritative too. Only None needs a runtime
            // query after initialization, including when no class was requested.
            let mut compatibility = module_info.map(|info| info.compatibility.clone());
            let target_class_id = match (requested_class_id, module_info) {
                (Some(requested), Some(info)) => Some(
                    info.resolve_class_id(requested)
                        .ok_or_else(|| {
                            Error::PluginLoadFailed(format!(
                                "class id {requested} is not declared by {}",
                                path.display()
                            ))
                        })?
                        .to_string(),
                ),
                (Some(requested), None) => {
                    let (target, mappings) =
                        super::module_info::resolve_factory_audio_class_id(&factory, requested)?;
                    compatibility = mappings;
                    Some(target)
                }
                (None, _) => None,
            };

            // Find and create the audio component
            log::debug!("Step 4: Creating audio component...");
            let (component, class_index) =
                Self::create_component(&factory, target_class_id.as_deref())?;
            log::debug!("Component created successfully (class index {class_index})");

            // Initialize component with a host-application context. Passing null here
            // crashes plugins that query the host (u-he, Waves, ...); see HostApplication.
            log::debug!("Step 5: Initializing component...");
            let init_result = component.initialize(context);
            if init_result != kResultOk {
                // A component that failed to initialize must NOT be terminated (terminate pairs
                // with a *successful* initialize), and must certainly not be driven on through
                // activateBus/setActive/process — so bail before anything else touches it. The
                // ComPtr releases it here and the module unloads as this frame unwinds.
                return Err(Error::PluginLoadFailed(format!(
                    "IComponent::initialize failed: {init_result:#x}"
                )));
            }
            log::debug!("Component initialized with result: {init_result:#x}");

            // The component is live from here: it may have spawned threads and registered
            // callbacks, so every failure below has to run the full ordered teardown before the
            // module unloads. The guard does that until the finished `PluginImpl` takes over.
            #[cfg(target_os = "linux")]
            let mut initialized =
                InitializedComponent::new(component.clone(), Arc::clone(&run_loop));
            #[cfg(not(target_os = "linux"))]
            let mut initialized = InitializedComponent::new(component.clone());

            // Some JUCE plugins construct a processor in getCompatibilityJSON
            // and hang without the live component's runtime (#69).
            let compatibility = compatibility
                .unwrap_or_else(|| super::module_info::optional_factory_compatibility(&factory));

            // VST3 3.7 requires hosts to query this after initialize and before activation.
            // Older processors do not expose it; `None` selects the safe legacy context.
            // A zero mask (`kNeedNothing`) is also treated as unspecified: Steinberg's
            // `AudioEffect` / `SingleComponentEffect` base classes implement
            // `IProcessContextRequirements` with `flags == 0` by default, so frameworks like
            // iPlug2 expose the interface without opting into any flags while still reading
            // `ProcessContext::tempo` (and dividing by 0 if left zeroed).
            let process_context_requirements = component
                .cast::<IProcessContextRequirements>()
                .and_then(|requirements| {
                    normalize_process_context_requirements(
                        requirements.getProcessContextRequirements(),
                    )
                });
            let prefetchable_support = Self::query_prefetchable_support(&component);

            // Get processor interface
            log::debug!("Step 7: Getting IAudioProcessor interface...");
            let processor = component.cast::<IAudioProcessor>().ok_or_else(|| {
                Error::InterfaceError("Component does not implement IAudioProcessor".to_string())
            })?;
            let (sample_size, supports_f32, supports_f64) = Self::select_sample_size(&processor)?;
            log::debug!("IAudioProcessor interface obtained");

            // Get or create controller (handles both single-component and separate controller)
            log::debug!("Step 9: Getting or creating controller...");
            // A component that directly implements IEditController is a single-component
            // plugin; this distinction matters for state restore (see `single_component`).
            let single_component = component.cast::<IEditController>().is_some();
            let controller = Self::get_or_create_controller(&component, &factory, context)?;
            initialized.attach_controller(controller.clone(), single_component);
            log::debug!(
                "Controller obtained: {} (single_component: {single_component})",
                controller.is_some()
            );

            // Create bounded latest-value parameter mirror sized to the plugin's parameter count,
            // and attach it to the component handler so editor drags coalesce independently of
            // bounded gesture/change queues.
            let initial_param_count = controller
                .as_ref()
                .map_or(0, |ctrl| ctrl.getParameterCount().max(0) as usize);
            let param_mirror = Arc::new(ParameterMirror::for_parameter_count(initial_param_count));

            // Create component handler for parameter change notifications
            log::debug!("Step 8: Creating component handler...");
            let parameter_changes = Arc::new(Mutex::new(Vec::with_capacity(MAX_EDITOR_FEEDBACK)));
            let component_handler = ComWrapper::new(
                ComponentHandler::new(parameter_changes.clone())
                    .with_parameter_mirror(Arc::clone(&param_mirror)),
            );
            log::debug!("Component handler created");

            // Connect component and controller if they are separate
            if let Some(ref ctrl) = controller {
                log::debug!("Step 10: Connecting component and controller...");
                let connection =
                    Self::connect_component_and_controller(&component, ctrl, connection_policy)?;
                initialized.attach_connection(connection);
                log::debug!("Component and controller connected");

                // Set component handler on controller for parameter change notifications
                log::debug!("Step 11: Setting component handler on controller...");
                if let Some(handler_ptr) = component_handler.as_com_ref::<IComponentHandler>() {
                    let result = ctrl.setComponentHandler(handler_ptr.as_ptr());
                    if result == kResultOk {
                        log::debug!("Component handler set on controller successfully");
                    } else {
                        log::warn!(
                            "Failed to set component handler on controller: {:#x}",
                            result
                        );
                    }
                } else {
                    log::error!("Failed to get IComponentHandler COM pointer");
                }

                if !single_component {
                    // A separate controller does not share the component's state implicitly. The
                    // initial synchronization belongs here: both objects are initialized and
                    // connected, while the component is still inactive.
                    let component_state =
                        create_memory_stream_with_metadata(None, StreamStateType::Project);
                    let component_state_ptr =
                        component_state.to_com_ptr::<IBStream>().ok_or_else(|| {
                            Error::InterfaceError(
                                "failed to create initial component-state stream".to_string(),
                            )
                        })?;
                    let get_state_result = component.getState(component_state_ptr.as_ptr());
                    if get_state_result == kResultOk || get_state_result == kResultTrue {
                        let controller_state = create_memory_stream_from_with_metadata(
                            component_state.to_vec(),
                            None,
                            StreamStateType::Project,
                        );
                        let controller_state_ptr =
                            controller_state.to_com_ptr::<IBStream>().ok_or_else(|| {
                                Error::InterfaceError(
                                    "failed to create initial controller-state stream".to_string(),
                                )
                            })?;
                        let set_state_result =
                            ctrl.setComponentState(controller_state_ptr.as_ptr());
                        if set_state_result != kResultOk
                            && set_state_result != kResultTrue
                            && set_state_result != kNotImplemented
                            && set_state_result != kResultFalse
                        {
                            return Err(Error::PluginLoadFailed(format!(
                                "initial controller state synchronization failed: \
                                 {set_state_result:#x}"
                            )));
                        }
                    } else if get_state_result != kNotImplemented
                        && get_state_result != kResultFalse
                    {
                        return Err(Error::PluginLoadFailed(format!(
                            "initial component state read failed: {get_state_result:#x}"
                        )));
                    }
                }
            }

            // Editor resize plumbing (an IPlugFrame the view can call into),
            // sharing the Linux IRunLoop registry with `host_app` so both
            // host-context and editor-frame registrations are serviced together.
            let editor_resize = Arc::new(Mutex::new(None));
            #[cfg(target_os = "linux")]
            let plug_frame = create_host_plug_frame(editor_resize.clone(), run_loop.clone());
            #[cfg(not(target_os = "linux"))]
            let plug_frame = create_host_plug_frame(editor_resize.clone());

            // Create event lists
            log::debug!("Step 13: Creating event lists...");
            let input_events = create_event_list();
            let output_events = create_event_list();
            log::debug!("Event lists created");

            // Extract plugin info from the factory and component. Keyed on the class that was
            // actually instantiated, so a multi-class factory reports the uid the host can
            // reload (or respawn under isolation) to get this same component back.
            let info = Self::extract_plugin_info(path, &factory, &component, class_index)?;

            let editor_capability = match editor_probe_policy {
                EditorProbePolicy::Lazy => {
                    if controller.is_some() {
                        EditorCapability::Unprobed
                    } else {
                        EditorCapability::Unsupported
                    }
                }
                EditorProbePolicy::ProbeOnLoad => {
                    let supported = controller.as_ref().is_some_and(|ctrl| {
                        let view_type = c"editor".as_ptr();
                        let view_ptr = ctrl.createView(view_type);
                        if !view_ptr.is_null() {
                            // Release the probe view; never call `removed()` on it — that pairs
                            // with `attached()`, and an unmatched `removed()` crashes some plugins
                            // that initialize their close state only on attach.
                            let _ = ComPtr::<IPlugView>::from_raw(view_ptr);
                            true
                        } else {
                            false
                        }
                    });
                    if supported {
                        EditorCapability::Supported
                    } else {
                        EditorCapability::Unsupported
                    }
                }
            };

            let mut updated_info = info;
            updated_info.has_gui = editor_capability == EditorCapability::Supported;

            host_app.configure_data_exchange(
                processor.as_ptr(),
                controller
                    .as_ref()
                    .and_then(|controller| controller.cast::<IDataExchangeReceiver>()),
            );

            log::info!(
                "Plugin info: {} by {}",
                updated_info.name,
                updated_info.vendor
            );

            let deferred_controller_sync = Arc::new(ArrayQueue::new(MAX_DEFERRED_CONTROLLER_SYNC));
            let control = Arc::new(ControlShared {
                controller: Mutex::new(controller.clone()),
                deferred: Arc::clone(&deferred_controller_sync),
                param_mirror,
                is_processing: Arc::new(AtomicBool::new(false)),
                in_process_call: Arc::new(AtomicBool::new(false)),
                data_exchange: host_app.data_exchange(),
                dirty: component_handler.dirty_flag(),
                notifications: component_handler.notification_queue(),
                spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
                units_stale: AtomicBool::new(false),
                component: Mutex::new(Some(component.clone())),
                restart: component_handler.restart_word(),
                lifecycle: AtomicI32::new(0),
                stale: AtomicU8::new(0),
                generation: AtomicU64::new(0),
                control_thread: thread::current().id(),
                editor: EditorShared {
                    view: Mutex::new(EditorView {
                        view: None,
                        scale: 1.0,
                    }),
                    plug_frame,
                    editor_resize,
                    #[cfg(target_os = "linux")]
                    run_loop: run_loop.clone(),
                    probe_policy: editor_probe_policy,
                    capability: AtomicU8::new(encode_editor_capability(editor_capability)),
                },
                class_uid: updated_info.uid.clone(),
                single_component,
                call_gate: ControlCallGate::new(),
            });

            let mut plugin = Self {
                component,
                processor,
                controller,
                single_component,
                info: updated_info,
                compatibility,
                is_active: false,
                is_processing: false,
                sample_rate: 44100.0,
                block_size: 512,
                applied_setup: None,
                process_mode: crate::plugin::ProcessMode::Realtime,
                process_context_requirements,
                prefetchable_support,
                sample_size,
                supports_f32,
                supports_f64,
                editor_probe_policy,
                bus_activation: BusActivationState::default(),
                note_tracker: NoteReleaseTracker::new(),
                midi_mapping_cache: MidiMappingCache::default(),
                program_change_cache: Vec::new(),
                live_controllers: ArrayQueue::new(256),
                cache_generations: CacheGenerations::default(),
                defer_cache_rebuilds: false,
                unit_cache: Mutex::new(None),
                process_data: None,
                component_handler: Some(component_handler),
                connection: initialized.take_connection(),
                pending_param_changes: Vec::with_capacity(MAX_PENDING_PARAM_CHANGES),
                dropped_param_changes: 0,
                gui_param_changes_for_host: Arc::new(Mutex::new(Vec::with_capacity(
                    MAX_EDITOR_FEEDBACK,
                ))),
                heard_edits: Vec::new(),
                input_param_changes: ComWrapper::new(ParameterChanges::default()),
                output_param_changes: ComWrapper::new(ParameterChanges::default()),
                deferred_controller_sync,
                control,
                input_events,
                output_events,
                chunk_events: Vec::with_capacity(MAX_QUEUED_EVENTS),
                output_events_owned: Arc::new(ArrayQueue::new(MAX_OUTPUT_MIDI)),
                #[cfg(target_os = "linux")]
                run_loop,
                _factory: Some(factory),
                _module: module,
                _host_app: host_app,
                control_thread: thread::current().id(),
                transport: crate::transport::TransportState::default(),
                continuous_samples: 0,
                latency: 0,
                tail: 0,
            };
            // From here on `plugin` owns the teardown: dropping it runs the same ordered
            // sequence the guard would.
            initialized.disarm();

            // IMidiMapping and unit/program metadata are controller calls and therefore belong
            // here on the loading thread, never in process() or a playback command drain.
            plugin.refresh_midi_mapping_cache();
            plugin.refresh_program_change_cache();

            // Give the processor its own currently-advertised arrangements before activating
            // buses and running the first setup. A refusal is legitimate (the plugin keeps its
            // layout); other failures are surfaced instead of being silently discarded.
            //
            // Bus activation MUST happen *after* `setBusArrangements`: plugins built on
            // frameworks like iPlug2 rebuild their audio `BusList` inside `setBusArrangements`,
            // which resets `bus->isActive()` to false on any bus activated beforehand.
            plugin.negotiate_default_bus_arrangements()?;
            log::debug!("Activating default buses...");
            plugin.bus_activation = Self::activate_default_buses(&plugin.component)?;
            log::debug!("Default buses activated");

            // VST3 lifecycle: `setupProcessing` and bus activation require an INACTIVE
            // component, and a plugin sizes its DSP buffers when it goes active, from the
            // ProcessSetup it was last given. So set up first, activate second — activating an
            // un-set-up component hands it whatever defaults it was born with.
            //
            // Both are best-effort here, and neither failure fails the load: this runs at the
            // internal default configuration (the host applies its real sample rate and block
            // size immediately after load), the plugin remains fully inspectable either way, and
            // `start_processing` re-runs both with the real settings and reports a genuine
            // failure there.
            if let Err(e) = plugin.setup_processing() {
                log::warn!("setupProcessing failed at load ({e}); deferring to start_processing");
            } else if let Err(e) = plugin.activate() {
                log::warn!(
                    "Component activation failed at load ({e}); deferring to start_processing"
                );
            }

            log::info!("=== PLUGIN LOADING COMPLETE ===");
            log::info!(
                "Has GUI: {}, Active: {}",
                plugin.info.has_gui,
                plugin.is_active
            );
            Ok(plugin)
        }
    }

    /// Put the component into the active state (`IComponent::setActive(true)`).
    ///
    /// Only valid once the component has been given a `ProcessSetup` — see the ordering note in
    /// [`Self::load`].
    fn activate(&mut self) -> Result<()> {
        let result = self.set_component_active(true);
        if result != kResultOk {
            return Err(Error::Other(format!(
                "Failed to activate component: {result:#x}"
            )));
        }
        self.is_active = true;
        Ok(())
    }

    fn set_component_active(&self, active: bool) -> tresult {
        if !active {
            self._host_app.flush_data_exchange();
            // The processor closes queues from its setActive(false) callback. Mark the host-side
            // gate inactive before entering that callback so closeQueue is accepted there.
            self._host_app.set_data_exchange_active(false);
        }
        let result = unsafe { self.component.setActive(u8::from(active)) };
        if result == kResultOk || result == kResultTrue {
            self._host_app.set_data_exchange_active(active);
        } else if !active {
            // Deactivation was rejected; the processor remains active and its queues stay live.
            self._host_app.set_data_exchange_active(true);
        }
        result
    }

    /// Describe the plugin class at `class_index` — the class [`Self::create_component`]
    /// actually instantiated, not merely the first audio class the factory lists. A factory can
    /// export several audio classes (a synth plus its effect sibling, or per-format variants),
    /// and the reported `uid` is what a host stores to reload this exact plugin.
    fn extract_plugin_info(
        path: &std::path::Path,
        factory: &ComPtr<IPluginFactory>,
        component: &ComPtr<IComponent>,
        class_index: i32,
    ) -> Result<PluginInfo> {
        unsafe {
            // Get factory info
            let mut factory_info: PFactoryInfo = std::mem::zeroed();
            factory.getFactoryInfo(&mut factory_info);
            let mut vendor = crate::internal::utils::c_str_to_string(&factory_info.vendor);

            let mut class_info: PClassInfo = std::mem::zeroed();
            if factory.getClassInfo(class_index, &mut class_info) != kResultOk {
                return Err(Error::PluginLoadFailed(format!(
                    "Could not read class info for the instantiated class (index {class_index})"
                )));
            }

            let mut name = crate::internal::utils::c_str_to_string(&class_info.name);
            let uid = crate::internal::utils::format_class_uid(&class_info.cid);

            // Count audio buses
            let audio_inputs = component.getBusCount(kAudio as i32, kInput as i32) as u32;
            let audio_outputs = component.getBusCount(kAudio as i32, kOutput as i32) as u32;

            // Real version + sub-categories via IPluginFactory2 when the factory
            // provides it; left empty (honest) rather than faked when it doesn't.
            let (mut version, mut category) = factory
                .cast::<IPluginFactory2>()
                .and_then(|f2| {
                    let mut info2: PClassInfo2 = std::mem::zeroed();
                    if f2.getClassInfo2(class_index, &mut info2) == kResultOk {
                        Some((
                            crate::internal::utils::c_str_to_string(&info2.version),
                            crate::internal::utils::c_str_to_string(&info2.subCategories),
                        ))
                    } else {
                        None
                    }
                })
                .unwrap_or_default();

            // Factory3 carries class/vendor/version names as UTF-16. Prefer it so non-ASCII
            // metadata is not mangled, while retaining Factory2/legacy fallbacks.
            if let Some(factory3) = factory.cast::<IPluginFactory3>() {
                let mut info3: PClassInfoW = std::mem::zeroed();
                if factory3.getClassInfoUnicode(class_index, &mut info3) == kResultOk {
                    let utf16 = |value: &[u16]| {
                        let end = value.iter().position(|&ch| ch == 0).unwrap_or(value.len());
                        String::from_utf16_lossy(&value[..end])
                    };
                    let unicode_name = utf16(&info3.name);
                    let unicode_vendor = utf16(&info3.vendor);
                    let unicode_version = utf16(&info3.version);
                    if !unicode_name.is_empty() {
                        name = unicode_name;
                    }
                    if !unicode_vendor.is_empty() {
                        vendor = unicode_vendor;
                    }
                    if !unicode_version.is_empty() {
                        version = unicode_version;
                    }
                    let unicode_category =
                        crate::internal::utils::c_str_to_string(&info3.subCategories);
                    if !unicode_category.is_empty() {
                        category = unicode_category;
                    }
                }
            }

            // MIDI capability from the presence of event buses, not a guess.
            let has_midi_input = component.getBusCount(kEvent as i32, kInput as i32) > 0;
            let has_midi_output = component.getBusCount(kEvent as i32, kOutput as i32) > 0;

            Ok(PluginInfo {
                path: path.to_path_buf(),
                name,
                vendor,
                version,
                category,
                uid,
                audio_inputs,
                audio_outputs,
                has_gui: false, // Will be updated by caller
                has_midi_input,
                has_midi_output,
            })
        }
    }

    /// Find and create the audio component from the factory, returning it together with the
    /// factory class index it came from (so the reported [`PluginInfo`] describes that class).
    unsafe fn create_component(
        factory: &ComPtr<IPluginFactory>,
        target_class_id: Option<&str>,
    ) -> Result<(ComPtr<IComponent>, i32)> {
        let num_classes = super::module_info::factory_class_count(factory)?;

        for i in 0..num_classes {
            let mut class_info = std::mem::zeroed();
            if factory.getClassInfo(i, &mut class_info) == kResultOk {
                let category = crate::internal::utils::c_str_to_string(&class_info.category);

                let class_id = crate::internal::utils::format_class_uid(&class_info.cid);
                let is_target = target_class_id.is_none_or(|target| {
                    crate::internal::utils::class_uid_matches(&class_id, target)
                });

                if category.contains("Audio Module Class") && is_target {
                    let mut component_ptr: *mut IComponent = ptr::null_mut();

                    let result = factory.createInstance(
                        class_info.cid.as_ptr() as *const std::os::raw::c_char,
                        IComponent::IID.as_ptr() as *const std::os::raw::c_char,
                        &mut component_ptr as *mut _ as *mut _,
                    );

                    if result == kResultOk && !component_ptr.is_null() {
                        let component = ComPtr::from_raw(component_ptr).ok_or_else(|| {
                            Error::PluginLoadFailed("Failed to create component".to_string())
                        })?;
                        return Ok((component, i));
                    }
                }
            }
        }

        Err(Error::PluginLoadFailed(match target_class_id {
            Some(class_id) => format!("Audio component class {class_id} was not found in plugin"),
            None => "No audio component found in plugin".to_string(),
        }))
    }

    /// Map the configured [`ProcessMode`](crate::plugin::ProcessMode) to the VST3 enum value.
    fn vst_process_mode(&self) -> i32 {
        match self.process_mode {
            crate::plugin::ProcessMode::Offline => ProcessModes_::kOffline as i32,
            crate::plugin::ProcessMode::Prefetch => ProcessModes_::kPrefetch as i32,
            crate::plugin::ProcessMode::Realtime => ProcessModes_::kRealtime as i32,
        }
    }

    #[allow(clippy::unnecessary_cast)]
    unsafe fn query_prefetchable_support(component: &ComPtr<IComponent>) -> Option<u32> {
        let support = component.cast::<IPrefetchableSupport>()?;
        let mut value = ePrefetchableSupport_::kIsNotYetPrefetchable as u32;
        let result = support.getPrefetchableSupport(&mut value);
        (result == kResultOk || result == kResultTrue).then_some(value)
    }

    unsafe fn select_sample_size(
        processor: &ComPtr<IAudioProcessor>,
    ) -> Result<(ProcessingSampleSize, bool, bool)> {
        let sample32 = SymbolicSampleSizes_::kSample32 as i32;
        let sample64 = SymbolicSampleSizes_::kSample64 as i32;
        let supports_f32 = processor.canProcessSampleSize(sample32) == kResultOk;
        let supports_f64 = processor.canProcessSampleSize(sample64) == kResultOk;
        if supports_f32 {
            return Ok((ProcessingSampleSize::F32, supports_f32, supports_f64));
        }
        if supports_f64 {
            return Ok((ProcessingSampleSize::F64, supports_f32, supports_f64));
        }
        Err(Error::InterfaceError(
            "plugin supports neither 32-bit nor 64-bit processing".to_string(),
        ))
    }

    unsafe fn negotiate_default_bus_arrangements(&self) -> Result<()> {
        let arrangements = self.bus_arrangements()?;
        let mut inputs = propose_default_bus_arrangements(&arrangements.inputs);
        let mut outputs = propose_default_bus_arrangements(&arrangements.outputs);
        let result = self.processor.setBusArrangements(
            inputs.as_mut_ptr(),
            inputs.len() as i32,
            outputs.as_mut_ptr(),
            outputs.len() as i32,
        );
        if result == kResultOk || result == kResultTrue || result == kResultFalse {
            if result == kResultFalse {
                log::debug!("plugin declined its advertised default bus arrangements");
            }
            Ok(())
        } else {
            Err(Error::InterfaceError(format!(
                "default setBusArrangements failed: {result:#x}"
            )))
        }
    }

    /// The configuration currently baked into the plugin via `setupProcessing`.
    fn current_setup(&self) -> AppliedSetup {
        AppliedSetup {
            sample_rate: self.sample_rate,
            block_size: self.block_size,
            process_mode: self.vst_process_mode(),
            symbolic_sample_size: self.sample_size.symbolic(),
        }
    }

    /// Set up processing with the current configuration. VST3 requires the component to be
    /// **inactive**; every caller either runs before the first activation or deactivates first.
    fn setup_processing(&mut self) -> Result<()> {
        unsafe {
            // Set up processing
            let setup = ProcessSetup {
                processMode: self.vst_process_mode(),
                symbolicSampleSize: self.sample_size.symbolic(),
                maxSamplesPerBlock: self.block_size as i32,
                sampleRate: self.sample_rate,
            };

            let result = self.processor.setupProcessing(&setup as *const _ as *mut _);
            if result != kResultOk {
                return Err(Error::InterfaceError(format!(
                    "Failed to setup processing: {:#x}",
                    result
                )));
            }

            // Create process data
            self.create_process_data()?;
            self.applied_setup = Some(self.current_setup());
            self.latency = self.processor.getLatencySamples();
            self.tail = self.processor.getTailSamples();

            Ok(())
        }
    }

    /// Create processing data structures
    // `as u32` on the StatesAndFlags_ constants is required where they are generated as
    // `i32`; on targets where they are already `u32` clippy flags it as redundant.
    #[allow(clippy::unnecessary_cast)]
    fn create_process_data(&mut self) -> Result<()> {
        unsafe {
            let mut data = Box::new(HostProcessData {
                process_data: std::mem::zeroed(),
                sample_buffers: match self.sample_size {
                    ProcessingSampleSize::F32 => HostSampleBuffers::F32(TypedSampleBuffers {
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        input_scratch: Vec::new(),
                        output_scratch: Vec::new(),
                        input_channel_ptrs: SendChannelPtrs(Vec::new()),
                        output_channel_ptrs: SendChannelPtrs(Vec::new()),
                        borrowed_input_ptrs: SendChannelPtrs(Vec::new()),
                        borrowed_output_ptrs: SendChannelPtrs(Vec::new()),
                    }),
                    ProcessingSampleSize::F64 => HostSampleBuffers::F64(TypedSampleBuffers {
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                        input_scratch: Vec::new(),
                        output_scratch: Vec::new(),
                        input_channel_ptrs: SendChannelPtrs(Vec::new()),
                        output_channel_ptrs: SendChannelPtrs(Vec::new()),
                        borrowed_input_ptrs: SendChannelPtrs(Vec::new()),
                        borrowed_output_ptrs: SendChannelPtrs(Vec::new()),
                    }),
                },
                input_bus_buffers: Vec::new(),
                output_bus_buffers: Vec::new(),
                process_context: std::mem::zeroed(),
                process_context_requirements: self.process_context_requirements,
            });

            // Initialize process context from unified TransportState.
            data.process_context.sampleRate = self.sample_rate;
            apply_transport_state_to_context(
                &mut data.process_context,
                &self.transport,
                self.process_context_requirements,
                self.continuous_samples,
            );
            if data.process_context.state & PROCESS_CONTEXT_SYSTEM_TIME_VALID != 0
                && self.transport.system_time_ns.is_none()
            {
                data.process_context.systemTime = current_system_time_nanos();
            }

            // Set up process data
            data.process_data.processMode = self.vst_process_mode();
            data.process_data.numSamples = self.block_size as i32;
            data.process_data.symbolicSampleSize = self.sample_size.symbolic();
            data.process_data.processContext = &mut data.process_context;

            // Set up event lists
            data.process_data.inputEvents = self
                .input_events
                .as_com_ref::<IEventList>()
                .map(|ptr| ptr.as_ptr())
                .unwrap_or(ptr::null_mut());
            data.process_data.outputEvents = self
                .output_events
                .as_com_ref::<IEventList>()
                .map(|ptr| ptr.as_ptr())
                .unwrap_or(ptr::null_mut());

            // Set up parameter changes
            data.process_data.inputParameterChanges = self
                .input_param_changes
                .as_com_ref::<IParameterChanges>()
                .map(|ptr| ptr.as_ptr())
                .unwrap_or(ptr::null_mut());
            data.process_data.outputParameterChanges = self
                .output_param_changes
                .as_com_ref::<IParameterChanges>()
                .map(|ptr| ptr.as_ptr())
                .unwrap_or(ptr::null_mut());

            // Prepare buffers
            self.prepare_buffers(&mut data)?;

            self.process_data = Some(data);
            Ok(())
        }
    }

    /// Prepare audio buffers based on plugin bus configuration
    unsafe fn prepare_buffers(&mut self, data: &mut HostProcessData) -> Result<()> {
        let input_bus_count = self.component.getBusCount(kAudio as i32, kInput as i32);
        let output_bus_count = self.component.getBusCount(kAudio as i32, kOutput as i32);
        data.input_bus_buffers.clear();
        data.output_bus_buffers.clear();

        let advertised_channel_count = |direction: i32, bus_idx: i32| {
            let mut bus_info: BusInfo = std::mem::zeroed();
            if self
                .component
                .getBusInfo(kAudio as i32, direction, bus_idx, &mut bus_info)
                == kResultOk
                && bus_info.channelCount > 0
            {
                return bus_info.channelCount;
            }
            // A failed or zero-channel getBusInfo must not remove the slot and shift every later
            // bus index. Fall back to the processor's arrangement, whose set bits define its
            // channels.
            let mut arrangement = 0u64;
            if self
                .processor
                .getBusArrangement(direction, bus_idx, &mut arrangement)
                == kResultOk
            {
                arrangement.count_ones() as i32
            } else {
                0
            }
        };

        let mut input_counts: Vec<i32> = (0..input_bus_count)
            .map(|bus_idx| advertised_channel_count(kInput as i32, bus_idx))
            .collect();
        let mut output_counts: Vec<i32> = (0..output_bus_count)
            .map(|bus_idx| advertised_channel_count(kOutput as i32, bus_idx))
            .collect();
        fill_missing_bus_channels(
            "input",
            &mut input_counts,
            &self.bus_activation.audio_inputs,
        );
        fill_missing_bus_channels(
            "output",
            &mut output_counts,
            &self.bus_activation.audio_outputs,
        );

        for count in input_counts {
            let mut bus: AudioBusBuffers = std::mem::zeroed();
            bus.numChannels = count;
            data.input_bus_buffers.push(bus);
        }
        for count in output_counts {
            let mut bus: AudioBusBuffers = std::mem::zeroed();
            bus.numChannels = count;
            data.output_bus_buffers.push(bus);
        }

        data.process_data.numInputs = data.input_bus_buffers.len() as i32;
        data.process_data.numOutputs = data.output_bus_buffers.len() as i32;

        match &mut data.sample_buffers {
            HostSampleBuffers::F32(samples) => {
                *samples = build_typed_sample_buffers(
                    self.block_size,
                    &data.input_bus_buffers,
                    &self.bus_activation.audio_inputs,
                    &data.output_bus_buffers,
                    &self.bus_activation.audio_outputs,
                );
                for (bus, pointers) in data
                    .input_bus_buffers
                    .iter_mut()
                    .zip(&mut samples.input_channel_ptrs.0)
                {
                    bus.__field0.channelBuffers32 = if pointers.is_empty() {
                        ptr::null_mut()
                    } else {
                        pointers.as_mut_ptr()
                    };
                }
                for (bus, pointers) in data
                    .output_bus_buffers
                    .iter_mut()
                    .zip(&mut samples.output_channel_ptrs.0)
                {
                    bus.__field0.channelBuffers32 = if pointers.is_empty() {
                        ptr::null_mut()
                    } else {
                        pointers.as_mut_ptr()
                    };
                }
            }
            HostSampleBuffers::F64(samples) => {
                *samples = build_typed_sample_buffers(
                    self.block_size,
                    &data.input_bus_buffers,
                    &self.bus_activation.audio_inputs,
                    &data.output_bus_buffers,
                    &self.bus_activation.audio_outputs,
                );
                for (bus, pointers) in data
                    .input_bus_buffers
                    .iter_mut()
                    .zip(&mut samples.input_channel_ptrs.0)
                {
                    bus.__field0.channelBuffers64 = if pointers.is_empty() {
                        ptr::null_mut()
                    } else {
                        pointers.as_mut_ptr()
                    };
                }
                for (bus, pointers) in data
                    .output_bus_buffers
                    .iter_mut()
                    .zip(&mut samples.output_channel_ptrs.0)
                {
                    bus.__field0.channelBuffers64 = if pointers.is_empty() {
                        ptr::null_mut()
                    } else {
                        pointers.as_mut_ptr()
                    };
                }
            }
        }

        data.process_data.inputs = if data.input_bus_buffers.is_empty() {
            ptr::null_mut()
        } else {
            data.input_bus_buffers.as_mut_ptr()
        };
        data.process_data.outputs = if data.output_bus_buffers.is_empty() {
            ptr::null_mut()
        } else {
            data.output_bus_buffers.as_mut_ptr()
        };

        log::debug!(
            "Prepared buffers: {} input buses, {} output buses, {} input channels, {} output channels",
            input_bus_count,
            output_bus_count,
            data.sample_buffers.input_channel_count(),
            data.sample_buffers.output_channel_count()
        );

        Ok(())
    }
}

impl PluginImpl {
    /// Process exactly `frames` samples starting at `frame_offset` within the caller's
    /// buffers. `frames` is always <= the configured `block_size`, which is what the plugin
    /// was set up to accept; `process` splits a larger caller block into successive chunks.
    ///
    /// The plugin-facing event list has already been staged with this chunk's events (see
    /// [`stage_chunk_events`]); queued parameter changes are selected the same way here, by the
    /// chunk their offset falls in. `is_last` marks the chunk that absorbs anything scheduled
    /// past the end of the caller's block.
    fn process_chunk(
        &mut self,
        buffers: &mut CallerAudioBuffers<'_, '_, '_, '_>,
        frame_offset: usize,
        frames: usize,
        is_last: bool,
    ) -> Result<()> {
        if let Some(ref mut data) = self.process_data {
            unsafe {
                // Clear output events only - input events should be preserved for processing
                self.output_events.clear();

                // Clear the output parameter queue too. VST3's ProcessData::outputParameterChanges
                // describes changes for the *current* processing block only (see
                // Steinberg::Vst::ProcessData / IParameterChanges docs); the reference
                // ParameterChanges host helper exposes clearQueue() for exactly this reset.
                // Without this, addParameterData()/addPoint() would keep appending to queues
                // from prior blocks, mixing stale points into new ones, growing point storage
                // unbounded, and risking a reallocation on the audio thread long after warm-up.
                self.output_param_changes.clear_all();

                // VST3 allows numSamples to vary up to the maximum given to setupProcessing; the
                // caller's block may be shorter (BufferSize::Default gives variable sizes) or, if
                // it was longer, `process` has already split it into chunks of at most that
                // maximum.
                let frames = frames.min(self.block_size);
                data.process_data.numSamples = frames as i32;

                // Feed the queued parameter changes that belong to this chunk into the
                // processor's input queue, rebased to the chunk — the same routing the events
                // got in `stage_chunk_events`, so automation and MIDI stay aligned across a
                // split block.
                for pc in &self.pending_param_changes {
                    if let Some(off) = chunk_offset(pc.sample_offset, frame_offset, frames, is_last)
                    {
                        self.input_param_changes.enqueue(pc.id, off, pc.value);
                    }
                }

                // Route parameter edits the plugin's *own editor* reported via performEdit into
                // the processor too, so turning a knob in the plugin GUI affects the audio — not
                // just the host's display. (Some plugins relay editor→processor internally over
                // the component/controller connection; others rely on the host to do this. We do
                // it unconditionally; a plugin that also self-relays just gets the same value
                // twice in the same block, which is idempotent.) Drained here at offset 0 and
                // stashed for the host's display poll (get_parameter_changes).
                let current_rev = self.control.restore_revision();
                if let Some(ref handler) = self.component_handler {
                    // The gestures go with the values only when a host asked for them here;
                    // otherwise they stay in the log for `take_parameter_edits`.
                    let heard = (self.heard_edits.capacity() > 0).then(|| HeardEdits {
                        handler,
                        heard: &mut self.heard_edits,
                        offset: i32::try_from(frame_offset).unwrap_or(i32::MAX),
                    });
                    if drain_editor_edits(
                        &handler.parameter_changes,
                        &self.input_param_changes,
                        &self.gui_param_changes_for_host,
                        heard,
                    ) {
                        // Also apply the coalesced latest editor value so a long drag that
                        // saturated `handler.parameter_changes` still delivers its final resting
                        // value to DSP at offset 0 (same-offset writes coalesce in place).
                        let input = &self.input_param_changes;
                        self.control
                            .param_mirror
                            .drain_editor_for_dsp(current_rev, |id, value| {
                                input.enqueue(id, 0, value);
                            });
                    }
                }

                // Whether this chunk wired borrowed caller slices directly into `ProcessData`
                // (zero-copy `f32` outputs, or true zero-copy `f32` in-place).
                let mut direct_inputs = false;
                let mut direct_outputs = false;

                match buffers {
                    CallerAudioBuffers::Flat(buffers) => {
                        data.sample_buffers
                            .copy_inputs_from(&buffers.inputs, frame_offset, frames);
                        data.sample_buffers.clear_outputs(frames);
                        data.sample_buffers.update_input_silence_flags(
                            &mut data.input_bus_buffers,
                            &self.bus_activation.audio_inputs,
                            frames,
                        );
                    }
                    CallerAudioBuffers::Buses(buffers) => {
                        data.sample_buffers.copy_inputs_from_buses(
                            &buffers.inputs,
                            frame_offset,
                            frames,
                            &data.input_bus_buffers,
                            &self.bus_activation.audio_inputs,
                        );
                        data.sample_buffers.clear_outputs(frames);
                        data.sample_buffers.update_input_silence_flags(
                            &mut data.input_bus_buffers,
                            &self.bus_activation.audio_inputs,
                            frames,
                        );
                    }
                    CallerAudioBuffers::Planar(planar) => {
                        data.sample_buffers.copy_inputs_from_planar(
                            planar.inputs,
                            frame_offset,
                            frames,
                            &data.input_bus_buffers,
                            &self.bus_activation.audio_inputs,
                        );
                        data.sample_buffers.update_input_silence_flags(
                            &mut data.input_bus_buffers,
                            &self.bus_activation.audio_inputs,
                            frames,
                        );
                        if frames > 0 {
                            if let HostSampleBuffers::F32(samples) = &mut data.sample_buffers {
                                for (bus_idx, bus_buf) in
                                    data.output_bus_buffers.iter_mut().enumerate()
                                {
                                    let is_active = self
                                        .bus_activation
                                        .audio_outputs
                                        .get(bus_idx)
                                        .copied()
                                        .unwrap_or(false);
                                    let ptrs = &mut samples.borrowed_output_ptrs.0[bus_idx];
                                    if is_active {
                                        let caller_bus = &mut planar.outputs[bus_idx];
                                        for (ch_idx, ch_slice) in
                                            caller_bus.channels.iter_mut().enumerate()
                                        {
                                            let slice =
                                                &mut ch_slice[frame_offset..frame_offset + frames];
                                            slice.fill(0.0);
                                            ptrs[ch_idx] = slice.as_mut_ptr();
                                        }
                                    } else {
                                        ptrs.fill(samples.output_scratch.as_mut_ptr());
                                        for ch_slice in planar.outputs[bus_idx].channels.iter_mut()
                                        {
                                            let start = frame_offset.min(ch_slice.len());
                                            let count =
                                                frames.min(ch_slice.len().saturating_sub(start));
                                            ch_slice[start..start + count].fill(0.0);
                                        }
                                    }
                                    bus_buf.__field0.channelBuffers32 = if ptrs.is_empty() {
                                        ptr::null_mut()
                                    } else {
                                        ptrs.as_mut_ptr()
                                    };
                                }
                                direct_outputs = true;
                            } else {
                                data.sample_buffers.clear_outputs(frames);
                            }
                        } else {
                            data.sample_buffers.clear_outputs(0);
                        }
                    }
                    CallerAudioBuffers::PlanarInPlace(in_place) => {
                        if frames > 0 {
                            if let HostSampleBuffers::F32(samples) = &mut data.sample_buffers {
                                // Copy any active auxiliary read-only input buses into internal
                                // `samples.inputs` so `&[f32]` immutability is strictly preserved
                                // while the matched main/in-place buses run true zero-copy in-place.
                                let in_place_count = in_place.buses.len();
                                let mut sample_input_idx = 0usize;
                                for (bus_idx, bus_buf) in
                                    data.input_bus_buffers.iter_mut().enumerate()
                                {
                                    let is_active = self
                                        .bus_activation
                                        .audio_inputs
                                        .get(bus_idx)
                                        .copied()
                                        .unwrap_or(false);
                                    let channels = bus_buf.numChannels.max(0) as usize;
                                    let in_ptrs = &mut samples.borrowed_input_ptrs.0[bus_idx];

                                    if bus_idx < in_place_count {
                                        let out_ptrs = &mut samples.borrowed_output_ptrs.0[bus_idx];
                                        if is_active {
                                            let caller_bus = &mut in_place.buses[bus_idx];
                                            let mut silence_mask = 0u64;
                                            for (ch_idx, ch_slice) in
                                                caller_bus.channels.iter_mut().enumerate()
                                            {
                                                let slice = &mut ch_slice
                                                    [frame_offset..frame_offset + frames];
                                                if ch_idx < 64
                                                    && slice.iter().all(|&sample| sample == 0.0)
                                                {
                                                    silence_mask |= 1u64 << ch_idx;
                                                }
                                                // Derive ONE raw pointer from the exclusively
                                                // borrowed `&mut [f32]` and expose it to both
                                                // input and output pointer tables for VST3
                                                // in-place processing; no Rust reference to
                                                // `in_place` is used again until after `process`
                                                // returns and pointers are restored.
                                                let ptr = slice.as_mut_ptr();
                                                in_ptrs[ch_idx] = ptr;
                                                out_ptrs[ch_idx] = ptr;
                                            }
                                            bus_buf.silenceFlags = silence_mask;
                                            sample_input_idx += channels;
                                        } else {
                                            in_ptrs.fill(samples.input_scratch.as_mut_ptr());
                                            out_ptrs.fill(samples.output_scratch.as_mut_ptr());
                                            bus_buf.silenceFlags =
                                                channel_mask(bus_buf.numChannels);
                                            for ch_slice in
                                                in_place.buses[bus_idx].channels.iter_mut()
                                            {
                                                let start = frame_offset.min(ch_slice.len());
                                                let count = frames
                                                    .min(ch_slice.len().saturating_sub(start));
                                                ch_slice[start..start + count].fill(0.0);
                                            }
                                        }
                                        data.output_bus_buffers[bus_idx]
                                            .__field0
                                            .channelBuffers32 = if out_ptrs.is_empty() {
                                            ptr::null_mut()
                                        } else {
                                            out_ptrs.as_mut_ptr()
                                        };
                                    } else if is_active {
                                        let aux_bus =
                                            &in_place.aux_inputs[bus_idx - in_place_count];
                                        let mut silence_mask = 0u64;
                                        for ch_idx in 0..channels {
                                            let dst =
                                                &mut samples.inputs[sample_input_idx + ch_idx];
                                            let src = &aux_bus.channels[ch_idx]
                                                [frame_offset..frame_offset + frames];
                                            dst[..frames].copy_from_slice(src);
                                            if ch_idx < 64
                                                && src.iter().all(|&sample| sample == 0.0)
                                            {
                                                silence_mask |= 1u64 << ch_idx;
                                            }
                                            in_ptrs[ch_idx] = dst.as_mut_ptr();
                                        }
                                        bus_buf.silenceFlags = silence_mask;
                                        sample_input_idx += channels;
                                    } else {
                                        in_ptrs.fill(samples.input_scratch.as_mut_ptr());
                                        bus_buf.silenceFlags = channel_mask(bus_buf.numChannels);
                                    }

                                    bus_buf.__field0.channelBuffers32 = if in_ptrs.is_empty() {
                                        ptr::null_mut()
                                    } else {
                                        in_ptrs.as_mut_ptr()
                                    };
                                }
                                direct_inputs = true;
                                direct_outputs = true;
                            } else {
                                data.sample_buffers.copy_inputs_from_planar_in_place(
                                    in_place,
                                    frame_offset,
                                    frames,
                                    &data.input_bus_buffers,
                                    &self.bus_activation.audio_inputs,
                                );
                                data.sample_buffers.clear_outputs(frames);
                                data.sample_buffers.update_input_silence_flags(
                                    &mut data.input_bus_buffers,
                                    &self.bus_activation.audio_inputs,
                                    frames,
                                );
                            }
                        } else {
                            data.sample_buffers.clear_outputs(0);
                        }
                    }
                }
                prepare_output_silence_flags(
                    &mut data.output_bus_buffers,
                    &self.bus_activation.audio_outputs,
                );

                // A zero-sample flush carries events/parameter queues only. The VST3 process
                // contract requires no audio buses or pointers for that call.
                let saved_audio_io = hide_audio_io_for_zero_sample(&mut data.process_data, frames);
                if data.process_context.state & PROCESS_CONTEXT_SYSTEM_TIME_VALID != 0
                    && self.transport.system_time_ns.is_none()
                {
                    data.process_context.systemTime = current_system_time_nanos();
                }
                let process_result = {
                    let _restore_guard = RestoreBusPointersGuard {
                        input_buses: data.input_bus_buffers.as_mut_ptr(),
                        input_bus_len: data.input_bus_buffers.len(),
                        output_buses: data.output_bus_buffers.as_mut_ptr(),
                        output_bus_len: data.output_bus_buffers.len(),
                        samples: &mut data.sample_buffers as *mut HostSampleBuffers,
                        restore_inputs: direct_inputs,
                        restore_outputs: direct_outputs,
                    };
                    struct ProcessCallGuard<'a>(&'a AtomicBool);
                    impl Drop for ProcessCallGuard<'_> {
                        fn drop(&mut self) {
                            self.0.store(false, Ordering::Release);
                        }
                    }
                    self._host_app.enter_data_exchange_process();
                    self.control.in_process_call.store(true, Ordering::Release);
                    let _process_call_guard = ProcessCallGuard(&self.control.in_process_call);
                    let result = self.processor.process(&mut data.process_data);
                    drop(_process_call_guard);
                    self._host_app.leave_data_exchange_process();
                    result
                };
                restore_process_audio_io(&mut data.process_data, saved_audio_io);

                // Everything from here to the output copy is per-block cleanup and MUST run even
                // when the plugin reported failure. Returning early instead would leave this
                // block's events and parameter changes queued, so the next block would re-deliver
                // every one of them — re-triggering held notes and growing the queues without
                // bound for as long as the plugin keeps failing.

                // Advance the transport so tempo-synced DSP (LFOs, sync'd delays/arps) sees
                // a moving playhead instead of a frozen time-0. The context describes the
                // block that was just processed; advancing here means the next block starts
                // at the new sample position.
                advance_transport_state(
                    &mut self.transport,
                    &mut self.continuous_samples,
                    self.sample_rate,
                    frames as i64,
                );
                apply_transport_state_to_context(
                    &mut data.process_context,
                    &self.transport,
                    data.process_context_requirements,
                    self.continuous_samples,
                );

                // Clear the staged input events AFTER processing, so the plugin got to see them
                // and the next chunk starts from an empty list.
                self.input_events.clear();
                // Clear the input parameter queue too, so this block's values don't
                // re-stick on the next block.
                self.input_param_changes.clear_all();

                // Processor-originated automation belongs to this block. Stage coalesced latest
                // values into the lock-free parameter mirror (for both control-thread controller
                // delivery and independent host observers), then clear on both success and
                // failure so stale points can never be re-reported. Never calls IEditController
                // from the DSP thread.
                let mirror = &self.control.param_mirror;
                self.output_param_changes
                    .for_each_active_point(|id, _offset, value| {
                        if value.is_finite() {
                            mirror.record_processor_output(id, value, current_rev);
                        }
                    });
                self.output_param_changes.clear_all();

                // Capture any MIDI the plugin emitted this block (arpeggiators, MPE, etc.).
                // Drain the event list in place (no `mem::take`) and push each converted event
                // into the lock-free output queue with `force_push`, which drops the oldest event
                // when full. No lock and no allocation on the audio thread even while MIDI flows.
                if !self.output_events.is_empty() {
                    let out = &self.output_events_owned;
                    self.output_events.drain_each(|event| {
                        out.force_push(event);
                    });
                }

                if process_result != kResultOk {
                    // Leave the caller's buffers as they were (the playback bridges pre-fill them
                    // with silence) rather than copying out whatever the failed call left behind.
                    Err(Error::ProcessFailed(process_result))
                } else {
                    if !direct_outputs {
                        data.sample_buffers.update_output_silence_flags(
                            &mut data.output_bus_buffers,
                            &self.bus_activation.audio_outputs,
                            frames,
                        );
                    }
                    match buffers {
                        CallerAudioBuffers::Flat(buffers) => data.sample_buffers.copy_outputs_to(
                            &mut buffers.outputs,
                            frame_offset,
                            frames,
                            &data.output_bus_buffers,
                            &self.bus_activation.audio_outputs,
                        ),
                        CallerAudioBuffers::Buses(buffers) => {
                            data.sample_buffers.copy_outputs_to_buses(
                                &mut buffers.outputs,
                                frame_offset,
                                frames,
                                &data.output_bus_buffers,
                                &self.bus_activation.audio_outputs,
                            )
                        }
                        CallerAudioBuffers::Planar(planar) => {
                            if direct_outputs {
                                for (bus_idx, bus_buf) in data.output_bus_buffers.iter().enumerate()
                                {
                                    if self
                                        .bus_activation
                                        .audio_outputs
                                        .get(bus_idx)
                                        .copied()
                                        .unwrap_or(false)
                                    {
                                        for (ch_idx, ch_slice) in
                                            planar.outputs[bus_idx].channels.iter_mut().enumerate()
                                        {
                                            if ch_idx < 64
                                                && bus_buf.silenceFlags & (1u64 << ch_idx) != 0
                                            {
                                                ch_slice[frame_offset..frame_offset + frames]
                                                    .fill(0.0);
                                            }
                                        }
                                    }
                                }
                            } else if frames > 0 {
                                data.sample_buffers.copy_outputs_to_planar(
                                    planar.outputs,
                                    frame_offset,
                                    frames,
                                    &data.output_bus_buffers,
                                    &self.bus_activation.audio_outputs,
                                );
                            }
                        }
                        CallerAudioBuffers::PlanarInPlace(in_place) => {
                            if direct_outputs {
                                for (bus_idx, bus_buf) in data.output_bus_buffers.iter().enumerate()
                                {
                                    if self
                                        .bus_activation
                                        .audio_outputs
                                        .get(bus_idx)
                                        .copied()
                                        .unwrap_or(false)
                                    {
                                        for (ch_idx, ch_slice) in
                                            in_place.buses[bus_idx].channels.iter_mut().enumerate()
                                        {
                                            if ch_idx < 64
                                                && bus_buf.silenceFlags & (1u64 << ch_idx) != 0
                                            {
                                                ch_slice[frame_offset..frame_offset + frames]
                                                    .fill(0.0);
                                            }
                                        }
                                    }
                                }
                            } else if frames > 0 {
                                data.sample_buffers.copy_outputs_to_planar_in_place(
                                    in_place.buses,
                                    frame_offset,
                                    frames,
                                    &data.output_bus_buffers,
                                    &self.bus_activation.audio_outputs,
                                );
                            }
                        }
                    }
                    Ok(())
                }
            }
        } else {
            Err(Error::Other("Process data not initialized".to_string()))
        }
    }

    /// Distribute the block's queued input events over its chunks and process each one.
    ///
    /// `total` is the caller's block length, already known non-zero by the caller; the empty
    /// block is handled separately (some plugins use a zero-sample call to flush pending
    /// parameter changes).
    fn process_chunks(
        &mut self,
        buffers: &mut CallerAudioBuffers<'_, '_, '_, '_>,
        total: usize,
    ) -> Result<()> {
        // `.max(1)`: a zero block size would make every chunk empty and never advance `offset`,
        // spinning forever on the audio thread. `Vst3HostBuilder::build` rejects 0, but
        // `block_size` is plain state and this loop must terminate regardless.
        let step = self.block_size.max(1);
        let mut offset = 0;
        while offset < total {
            let frames = (total - offset).min(step);
            let is_last = offset + frames >= total;
            stage_chunk_events(
                &mut self.chunk_events,
                &self.input_events,
                offset,
                frames,
                is_last,
            );
            self.process_chunk(buffers, offset, frames, is_last)?;
            offset += frames;
        }
        Ok(())
    }

    fn current_audio_bus_layout(&self) -> Result<AudioBusLayout> {
        let data = self
            .process_data
            .as_ref()
            .ok_or_else(|| Error::Other("Process data not initialized".to_string()))?;
        let side = |buses: &[AudioBusBuffers], active: &[bool]| {
            buses
                .iter()
                .enumerate()
                .map(|(index, bus)| AudioBusConfig {
                    channel_count: bus.numChannels.max(0) as usize,
                    active: active.get(index).copied().unwrap_or(false),
                })
                .collect()
        };
        Ok(AudioBusLayout {
            inputs: side(&data.input_bus_buffers, &self.bus_activation.audio_inputs),
            outputs: side(&data.output_bus_buffers, &self.bus_activation.audio_outputs),
        })
    }

    fn validate_bus_buffers(&self, buffers: &BusAudioBuffers) -> Result<()> {
        let data = self
            .process_data
            .as_ref()
            .ok_or_else(|| Error::Other("Process data not initialized".to_string()))?;
        let validate = |label: &str,
                        supplied: &[AudioBusBuffer],
                        expected: &[AudioBusBuffers],
                        active: &[bool]|
         -> Result<()> {
            if supplied.len() != expected.len() {
                return Err(Error::Other(format!(
                    "{label} bus count mismatch: expected {}, got {}",
                    expected.len(),
                    supplied.len()
                )));
            }
            for (index, (supplied, expected)) in supplied.iter().zip(expected).enumerate() {
                let expected_active = active.get(index).copied().unwrap_or(false);
                if supplied.active != expected_active {
                    return Err(Error::Other(format!(
                        "{label} bus {index} activation is stale: expected {expected_active}, got {}",
                        supplied.active
                    )));
                }
                let expected_channels = expected.numChannels.max(0) as usize;
                if supplied.channels.len() != expected_channels {
                    return Err(Error::Other(format!(
                        "{label} bus {index} channel count mismatch: expected {expected_channels}, got {}",
                        supplied.channels.len()
                    )));
                }
            }
            Ok(())
        };
        validate(
            "input",
            &buffers.inputs,
            &data.input_bus_buffers,
            &self.bus_activation.audio_inputs,
        )?;
        validate(
            "output",
            &buffers.outputs,
            &data.output_bus_buffers,
            &self.bus_activation.audio_outputs,
        )
    }

    fn current_event_bus_layout(&self) -> Result<EventBusLayout> {
        unsafe {
            let read_side = |direction: i32, active_states: &[bool]| -> Vec<EventBusInfo> {
                let count = self.component.getBusCount(kEvent as i32, direction).max(0);
                let mut out = Vec::with_capacity(count as usize);
                for index in 0..count {
                    let mut info: BusInfo = std::mem::zeroed();
                    let active = active_states.get(index as usize).copied().unwrap_or(false);
                    if self
                        .component
                        .getBusInfo(kEvent as i32, direction, index, &mut info)
                        == kResultOk
                    {
                        out.push(EventBusInfo {
                            index: index as usize,
                            name: crate::internal::utils::vst_string_to_string(&info.name),
                            channel_count: info.channelCount.max(0) as usize,
                            bus_type: PublicBusType::from_raw(info.busType),
                            flags: info.flags,
                            active,
                        });
                    } else {
                        out.push(EventBusInfo {
                            index: index as usize,
                            name: String::new(),
                            channel_count: 0,
                            bus_type: PublicBusType::Aux,
                            flags: 0,
                            active,
                        });
                    }
                }
                out
            };

            Ok(EventBusLayout {
                inputs: read_side(kInput as i32, &self.bus_activation.event_inputs),
                outputs: read_side(kOutput as i32, &self.bus_activation.event_outputs),
            })
        }
    }

    fn current_bus_topology(&self) -> Result<PluginBusTopology> {
        let event = self.current_event_bus_layout()?;
        unsafe {
            let read_audio = |direction: i32, active_states: &[bool]| -> Vec<AudioBusInfo> {
                let count = self.component.getBusCount(kAudio as i32, direction).max(0);
                let mut out = Vec::with_capacity(count as usize);
                for index in 0..count {
                    let mut info: BusInfo = std::mem::zeroed();
                    let mut raw_arr: u64 = 0;
                    let has_arr = self
                        .processor
                        .getBusArrangement(direction, index, &mut raw_arr)
                        == kResultOk;
                    let arrangement =
                        PublicSpeakerArrangement::from_raw(if has_arr { raw_arr } else { 0 });
                    let active = active_states.get(index as usize).copied().unwrap_or(false);
                    if self
                        .component
                        .getBusInfo(kAudio as i32, direction, index, &mut info)
                        == kResultOk
                    {
                        out.push(AudioBusInfo {
                            index: index as usize,
                            name: crate::internal::utils::vst_string_to_string(&info.name),
                            channel_count: info.channelCount.max(0) as usize,
                            bus_type: PublicBusType::from_raw(info.busType),
                            flags: info.flags,
                            active,
                            arrangement,
                        });
                    } else {
                        out.push(AudioBusInfo {
                            index: index as usize,
                            name: String::new(),
                            channel_count: arrangement.channel_count(),
                            bus_type: PublicBusType::Aux,
                            flags: 0,
                            active,
                            arrangement,
                        });
                    }
                }
                out
            };

            Ok(PluginBusTopology {
                audio_inputs: read_audio(kInput as i32, &self.bus_activation.audio_inputs),
                audio_outputs: read_audio(kOutput as i32, &self.bus_activation.audio_outputs),
                event_inputs: event.inputs,
                event_outputs: event.outputs,
            })
        }
    }

    fn current_capabilities(&self) -> Result<PluginCapabilities> {
        let controller_architecture = match (&self.controller, self.single_component) {
            (None, _) => ControllerArchitecture::ProcessorOnly,
            (Some(_), true) => ControllerArchitecture::SingleComponent,
            (Some(_), false) => ControllerArchitecture::SplitComponent,
        };
        let supports_units = self
            .controller
            .as_ref()
            .is_some_and(|c| c.cast::<IUnitInfo>().is_some());
        let supports_note_expression = self
            .controller
            .as_ref()
            .is_some_and(|c| c.cast::<INoteExpressionController>().is_some());
        let supports_midi_mapping = self.controller.as_ref().is_some_and(|c| {
            c.cast::<IMidiMapping2>().is_some() || c.cast::<IMidiMapping>().is_some()
        });
        let supports_keyswitches = self
            .controller
            .as_ref()
            .is_some_and(|c| c.cast::<IKeyswitchController>().is_some());
        let sample_precision = match self.sample_size {
            ProcessingSampleSize::F32 => SamplePrecision::F32,
            ProcessingSampleSize::F64 => SamplePrecision::F64,
        };
        Ok(PluginCapabilities {
            hosting_mode: HostingMode::InProcess,
            controller_architecture,
            supports_independent_controller: matches!(
                controller_architecture,
                ControllerArchitecture::SplitComponent
            ),
            has_connection_point: self.connection.is_some(),
            supports_control_link: true,
            sample_precision,
            supports_f32: self.supports_f32,
            supports_f64: self.supports_f64,
            supports_in_place_processing: self.current_supports_in_place(),
            editor_probe_policy: self.editor_probe_policy,
            editor_capability: self.control.editor_capability(),
            supports_units,
            supports_note_expression,
            supports_midi_mapping,
            supports_keyswitches,
            prefetchable_support: self.prefetchable_support,
            latency_samples: self.latency,
            tail_samples: self.tail,
        })
    }

    fn current_supports_in_place(&self) -> bool {
        self.sample_size == ProcessingSampleSize::F32
            && self
                .current_audio_bus_layout()
                .is_ok_and(|layout| audio_layout_supports_in_place(&layout))
    }

    fn sync_cached_live_metadata(&mut self) {
        unsafe {
            let audio_in = self
                .component
                .getBusCount(kAudio as i32, kInput as i32)
                .max(0) as usize;
            let audio_out = self
                .component
                .getBusCount(kAudio as i32, kOutput as i32)
                .max(0) as usize;
            let event_in = self
                .component
                .getBusCount(kEvent as i32, kInput as i32)
                .max(0) as usize;
            let event_out = self
                .component
                .getBusCount(kEvent as i32, kOutput as i32)
                .max(0) as usize;

            self.info.audio_inputs = audio_in as u32;
            self.info.audio_outputs = audio_out as u32;
            self.info.has_midi_input = event_in > 0;
            self.info.has_midi_output = event_out > 0;
            self.info.has_gui = self.control.editor_capability() == EditorCapability::Supported;

            self.bus_activation.audio_inputs.resize(audio_in, false);
            self.bus_activation.audio_outputs.resize(audio_out, false);
            self.bus_activation.event_inputs.resize(event_in, false);
            self.bus_activation.event_outputs.resize(event_out, false);

            self.prefetchable_support = Self::query_prefetchable_support(&self.component);
            self.latency = self.processor.getLatencySamples();
            self.tail = self.processor.getTailSamples();
        }
    }

    fn process_buffer_view(
        &mut self,
        buffers: &mut CallerAudioBuffers<'_, '_, '_, '_>,
    ) -> Result<()> {
        if !self.is_active || !self.is_processing {
            return Err(Error::NotProcessing);
        }

        let _denormal = crate::internal::denormal::DenormalGuard::new();
        let total = buffers.frame_count(self.block_size);

        // Fast path for the common single-chunk case (`total <= self.block_size`): keep queued
        // input events directly inside `self.input_events` and clamp offsets in place instead of
        // draining through `self.chunk_events` and moving them back.
        let result = if total <= self.block_size {
            self.input_events.clamp_offsets_in_place(total);
            self.process_chunk(buffers, 0, total, true)
        } else {
            self.input_events.take_into_slots(&mut self.chunk_events);
            let res = self.process_chunks(buffers, total);
            return_unstaged_events(&mut self.chunk_events, &self.input_events);
            res
        };

        self.pending_param_changes.clear();
        // Flush any deferred note-offs and panic CC resets now that the block drained the
        // queues, preserving exact FIFO release order before the next block's new events arrive.
        self.note_tracker.flush_releases(&self.input_events);
        self.flush_pending_panic_ccs();
        result
    }
}

impl PluginInternal for PluginImpl {
    fn midi_controller_assignments(
        &self,
        direction: crate::audio::BusDirection,
    ) -> Result<Vec<crate::midi::MidiControllerAssignment>> {
        Ok(match direction {
            crate::audio::BusDirection::Input => &self.midi_mapping_cache.mapped,
            crate::audio::BusDirection::Output => &self.midi_mapping_cache.output,
        }
        .clone())
    }
    fn send_midi_controller_at(
        &mut self,
        bus: i32,
        channel: MidiChannel,
        controller: crate::midi::MidiController,
        value: f64,
        offset: i32,
    ) -> Result<()> {
        if let crate::midi::MidiController::Midi1(cc) = controller {
            if !self.midi_mapping_cache.has_multi_midi1 {
                if let Some(param_id) =
                    self.midi_mapping_cache
                        .get(bus, channel.as_index() as i16, cc)
                {
                    self.queue_processor_parameter_at(param_id, value, offset)?;
                }
                return Ok(());
            }
        }
        // Copy one small assignment at a time: no allocation on the audio thread.
        for i in 0..self.midi_mapping_cache.mapped.len() {
            let mapping = self.midi_mapping_cache.mapped[i];
            if mapping.bus == bus && mapping.channel == channel && mapping.controller == controller
            {
                self.queue_processor_parameter_at(mapping.parameter_id, value, offset)?;
            }
        }
        Ok(())
    }
    fn notify_live_midi_controller(
        &mut self,
        bus: i32,
        channel: MidiChannel,
        controller: crate::midi::MidiController,
    ) -> Result<bool> {
        self.ensure_control_thread("MIDI learn notification")?;
        Ok(self
            .controller
            .as_ref()
            .is_some_and(|c| super::midi_mapping::learn(c, bus, channel, controller)))
    }
    fn send_live_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        self.send_midi_event(event)?;
        if let Some(address) = event.controller_address() {
            self.live_controllers.force_push(address);
        }
        Ok(())
    }
    fn keyswitches(
        &self,
        bus: i32,
        channel: MidiChannel,
    ) -> Result<Vec<crate::midi::KeyswitchInfo>> {
        self.ensure_control_thread("keyswitch query")?;
        let Some(controller) = self
            .controller
            .as_ref()
            .and_then(|c| c.cast::<IKeyswitchController>())
        else {
            return Ok(Vec::new());
        };
        // SAFETY: queried on the UI thread; output structs are initialized and bounded.
        unsafe {
            let count = controller.getKeyswitchCount(bus, channel.as_index() as i16);
            if !(0..=4096).contains(&count) {
                return Err(Error::Other("invalid keyswitch count".into()));
            }
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let mut info: vst3::Steinberg::Vst::KeyswitchInfo = std::mem::zeroed();
                if controller.getKeyswitchInfo(bus, channel.as_index() as i16, i, &mut info)
                    == kResultOk
                {
                    out.push(crate::midi::KeyswitchInfo {
                        type_id: info.typeId,
                        title: super::utils::vst_string_to_string(&info.title),
                        short_title: super::utils::vst_string_to_string(&info.shortTitle),
                        key_min: info.keyswitchMin,
                        key_max: info.keyswitchMax,
                        remapped_key: (info.keyRemapped >= 0).then_some(info.keyRemapped),
                        unit_id: info.unitId,
                        flags: info.flags,
                    });
                }
            }
            Ok(out)
        }
    }

    fn set_transport_position(&mut self, position: crate::plugin::TransportPosition) -> Result<()> {
        self.transport.set_position(position);
        self.sync_process_context();
        Ok(())
    }
    fn transport_position(&self) -> Result<crate::plugin::TransportPosition> {
        Ok(self.transport.position())
    }
    fn set_transport_state(&mut self, state: crate::transport::TransportState) -> Result<()> {
        self.transport = state;
        self.sync_process_context();
        Ok(())
    }
    fn transport_state(&self) -> Result<crate::transport::TransportState> {
        Ok(self.transport)
    }
    fn continuous_time_samples(&self) -> Result<i64> {
        Ok(self.continuous_samples)
    }
    fn set_recording(&mut self, recording: bool) -> Result<()> {
        self.transport.recording = recording;
        self.sync_process_context();
        Ok(())
    }
    fn set_cycle(
        &mut self,
        active: bool,
        cycle: Option<crate::transport::TransportCycle>,
    ) -> Result<()> {
        self.transport.cycle_active = active;
        self.transport.cycle = cycle;
        self.transport.validity.cycle = cycle.is_some();
        self.sync_process_context();
        Ok(())
    }
    fn set_bar_position(&mut self, bar_position_music: Option<f64>) -> Result<()> {
        self.transport.bar_position_music = bar_position_music;
        self.transport.validity.bar_position = bar_position_music.is_some();
        self.sync_process_context();
        Ok(())
    }

    fn set_parameter(&mut self, id: u32, value: f64) -> Result<()> {
        self.set_parameter_at(id, value, 0)
    }

    fn set_parameter_at(&mut self, id: u32, value: f64, sample_offset: i32) -> Result<()> {
        if self.controller.is_none() {
            return Err(Error::InterfaceError("No controller available".to_string()));
        }
        // VST3 requires both halves: the controller (for GUI/display/formatting) and the
        // processor's input queue (so the change reaches the audio DSP) at `sample_offset` in
        // the next process() block. `queue_processor_parameter_at` owns both.
        self.queue_processor_parameter_at(id, value, sample_offset)
    }

    fn queue_processor_parameter_at(
        &mut self,
        id: u32,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        // Every route into the processor queue also updates the controller, so a value set
        // through `AudioHandle`/`RtControl` (or a mapped MIDI controller) is reflected by the
        // plugin's own editor, `get_parameter`, `format_parameter` and saved state — deferred
        // to the control thread when it arrives from the audio callback.
        self.mirror_parameter_to_controller(id, value);
        self.control.param_mirror.record_host_input(id, value);
        if self.pending_param_changes.len() >= MAX_PENDING_PARAM_CHANGES {
            // Only reachable when nothing is draining the queue (the plugin isn't
            // processing), so the dropped change would have arrived as part of a stale flood
            // anyway. The controller half above still ran, so the plugin's own display
            // stays correct.
            self.dropped_param_changes += 1;
            log::warn!(
                "dropping parameter change for {id}, queue full at \
                     {MAX_PENDING_PARAM_CHANGES} (is the plugin processing?); \
                     {} dropped so far",
                self.dropped_param_changes
            );
            return Ok(());
        }
        self.pending_param_changes.push(ParameterChange {
            id,
            value,
            sample_offset,
        });
        Ok(())
    }

    fn set_parameter_batch(&mut self, changes: &[ParameterChange]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if self.controller.is_none() {
            return Err(Error::InterfaceError("No controller available".to_string()));
        }
        if changes.len() > MAX_PENDING_PARAM_CHANGES {
            return Err(Error::InvalidParameter(format!(
                "parameter batch length {} exceeds maximum {MAX_PENDING_PARAM_CHANGES}",
                changes.len()
            )));
        }
        for (index, change) in changes.iter().enumerate() {
            if !change.value.is_finite() || !(0.0..=1.0).contains(&change.value) {
                return Err(Error::InvalidParameter(format!(
                    "batch entry {index} (parameter {}): value {} is out of range [0.0, 1.0]",
                    change.id, change.value
                )));
            }
            if change.sample_offset < 0 {
                return Err(Error::InvalidParameter(format!(
                    "batch entry {index} (parameter {}): sample_offset {} must be non-negative",
                    change.id, change.sample_offset
                )));
            }
        }
        let available = MAX_PENDING_PARAM_CHANGES.saturating_sub(self.pending_param_changes.len());
        if changes.len() > available {
            return Err(Error::Other(format!(
                "parameter change queue full: {} pending + {} in batch exceeds capacity \
                 {MAX_PENDING_PARAM_CHANGES}",
                self.pending_param_changes.len(),
                changes.len()
            )));
        }
        // Reuse the existing controller mirror and pending queue (no second automation path).
        for change in changes {
            self.mirror_parameter_to_controller(change.id, change.value);
            self.control
                .param_mirror
                .record_host_input(change.id, change.value);
            self.pending_param_changes.push(*change);
        }
        Ok(())
    }

    fn set_tempo(&mut self, bpm: f64) -> Result<()> {
        self.update_tempo(bpm);
        Ok(())
    }

    fn set_time_signature(&mut self, numerator: i32, denominator: i32) -> Result<()> {
        self.update_time_signature(numerator, denominator);
        Ok(())
    }

    fn set_playing(&mut self, playing: bool) -> Result<()> {
        self.update_playing(playing);
        Ok(())
    }

    fn get_parameter(&self, id: u32) -> Result<f64> {
        self.deliver_controller_feedback();
        if let Some(ref controller) = self.controller {
            unsafe { Ok(controller.getParamNormalized(id)) }
        } else {
            Err(Error::InterfaceError("No controller available".to_string()))
        }
    }

    fn get_all_parameters(&self) -> Result<Vec<Parameter>> {
        self.deliver_controller_feedback();
        if let Some(ref controller) = self.controller {
            Ok(read_controller_parameters(controller))
        } else {
            Ok(Vec::new())
        }
    }

    fn format_parameter(&self, id: u32, normalized: f64) -> Result<String> {
        self.deliver_controller_feedback();
        if let Some(ref controller) = self.controller {
            format_controller_parameter(controller, id, normalized)
        } else {
            Err(Error::InterfaceError("No controller available".to_string()))
        }
    }

    fn parse_parameter(&self, id: u32, text: &str) -> Result<f64> {
        self.deliver_controller_feedback();
        if let Some(ref controller) = self.controller {
            parse_controller_parameter(controller, id, text)
        } else {
            Err(Error::InterfaceError("No controller available".to_string()))
        }
    }

    fn process(&mut self, buffers: &mut AudioBuffers) -> Result<()> {
        self.process_buffer_view(&mut CallerAudioBuffers::Flat(buffers))
    }

    fn audio_bus_layout(&self) -> Result<AudioBusLayout> {
        self.current_audio_bus_layout()
    }

    fn process_buses(&mut self, buffers: &mut BusAudioBuffers) -> Result<()> {
        self.validate_bus_buffers(buffers)?;
        self.process_buffer_view(&mut CallerAudioBuffers::Buses(buffers))
    }

    fn process_planar(&mut self, buffers: &mut PlanarAudioBuffers<'_, '_, '_>) -> Result<()> {
        {
            let data = self
                .process_data
                .as_ref()
                .ok_or_else(|| Error::Other("Process data not initialized".to_string()))?;
            let in_active = &self.bus_activation.audio_inputs;
            let out_active = &self.bus_activation.audio_outputs;
            validate_planar_buffers_against_iter(
                data.input_bus_buffers
                    .iter()
                    .enumerate()
                    .map(|(index, bus)| AudioBusConfig {
                        channel_count: bus.numChannels.max(0) as usize,
                        active: in_active.get(index).copied().unwrap_or(false),
                    }),
                data.output_bus_buffers
                    .iter()
                    .enumerate()
                    .map(|(index, bus)| AudioBusConfig {
                        channel_count: bus.numChannels.max(0) as usize,
                        active: out_active.get(index).copied().unwrap_or(false),
                    }),
                buffers,
            )?;
        }
        self.process_buffer_view(&mut CallerAudioBuffers::Planar(buffers))
    }

    fn process_planar_in_place(
        &mut self,
        buffers: &mut PlanarInPlaceBuffers<'_, '_, '_>,
    ) -> Result<()> {
        {
            let data = self
                .process_data
                .as_ref()
                .ok_or_else(|| Error::Other("Process data not initialized".to_string()))?;
            let in_active = &self.bus_activation.audio_inputs;
            let out_active = &self.bus_activation.audio_outputs;
            validate_planar_in_place_against_iter(
                data.input_bus_buffers
                    .iter()
                    .enumerate()
                    .map(|(index, bus)| AudioBusConfig {
                        channel_count: bus.numChannels.max(0) as usize,
                        active: in_active.get(index).copied().unwrap_or(false),
                    }),
                data.output_bus_buffers
                    .iter()
                    .enumerate()
                    .map(|(index, bus)| AudioBusConfig {
                        channel_count: bus.numChannels.max(0) as usize,
                        active: out_active.get(index).copied().unwrap_or(false),
                    }),
                buffers,
            )?;
        }
        self.process_buffer_view(&mut CallerAudioBuffers::PlanarInPlace(buffers))
    }

    fn supports_in_place_processing(&self) -> bool {
        self.current_supports_in_place()
    }

    fn event_bus_layout(&self) -> Result<EventBusLayout> {
        self.current_event_bus_layout()
    }

    fn bus_topology(&self) -> Result<PluginBusTopology> {
        self.current_bus_topology()
    }

    fn capabilities(&self) -> Result<PluginCapabilities> {
        self.current_capabilities()
    }

    fn live_info(&self) -> Option<PluginInfo> {
        let mut info = self.info.clone();
        info.has_gui = self.control.editor_capability() == EditorCapability::Supported;
        Some(info)
    }

    fn refresh_live_metadata(&mut self) -> Result<()> {
        self.sync_cached_live_metadata();
        Ok(())
    }

    fn editor_capability(&self) -> EditorCapability {
        self.control.editor_capability()
    }

    fn editor_probe_policy(&self) -> EditorProbePolicy {
        self.editor_probe_policy
    }

    fn reconfigure(&mut self, sample_rate: f64, block_size: usize) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot reconfigure while processing".to_string(),
            ));
        }
        // VST3 requires the component to be inactive when setupProcessing is called.
        let was_active = self.is_active;
        if was_active {
            let result = self.set_component_active(false);
            if result != kResultOk && result != kResultTrue {
                return Err(Error::Other(format!(
                    "Failed to deactivate before reconfigure: {result:#x}"
                )));
            }
            self.is_active = false;
        }

        let (old_sr, old_bs) = (self.sample_rate, self.block_size);
        self.sample_rate = sample_rate;
        self.block_size = block_size;

        // Re-run setupProcessing and rebuild process data / buffers for the new size. On
        // failure restore the cached config so it stays consistent with the still-current
        // (previous) process_data — `process_data` is only swapped in on success. The
        // component is left inactive; `start_processing` reactivates and re-runs setup.
        if let Err(e) = self.setup_processing() {
            self.sample_rate = old_sr;
            self.block_size = old_bs;
            return Err(e);
        }

        if was_active {
            let result = self.set_component_active(true);
            if result != kResultOk {
                return Err(Error::Other(format!(
                    "Failed to reactivate after reconfigure: {:#x}",
                    result
                )));
            }
            self.is_active = true;
        }
        self.sync_cached_live_metadata();
        Ok(())
    }

    #[allow(clippy::unnecessary_cast)]
    fn set_process_mode(&mut self, mode: crate::plugin::ProcessMode) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot set process mode while processing".to_string(),
            ));
        }
        if mode == crate::plugin::ProcessMode::Prefetch {
            match self.prefetchable_support {
                Some(value)
                    if value == ePrefetchableSupport_::kIsNeverPrefetchable as u32
                        || value == ePrefetchableSupport_::kIsNotYetPrefetchable as u32 =>
                {
                    return Err(Error::Other(
                        "plugin currently reports that prefetch processing is unsupported"
                            .to_string(),
                    ));
                }
                // A processor without IPrefetchableSupport predates the policy interface. Keep
                // the legacy behaviour and let setupProcessing accept or reject kPrefetch.
                _ => {}
            }
        }
        // VST3 requires the component inactive for setupProcessing; mirror reconfigure.
        let was_active = self.is_active;
        if was_active {
            let result = self.set_component_active(false);
            if result != kResultOk && result != kResultTrue {
                return Err(Error::Other(format!(
                    "Failed to deactivate before set_process_mode: {result:#x}"
                )));
            }
            self.is_active = false;
        }

        // Store the mode first so setup_processing bakes it into BOTH ProcessSetup and
        // the freshly rebuilt process_data; restore it if setup fails so the cached mode
        // always reflects the last successfully-applied configuration.
        let old_mode = self.process_mode;
        self.process_mode = mode;
        if let Err(e) = self.setup_processing() {
            self.process_mode = old_mode;
            return Err(e);
        }

        if was_active {
            let result = self.set_component_active(true);
            if result != kResultOk {
                return Err(Error::Other(format!(
                    "Failed to reactivate after set_process_mode: {:#x}",
                    result
                )));
            }
            self.is_active = true;
        }
        Ok(())
    }

    fn bus_arrangements(&self) -> Result<crate::audio::BusArrangements> {
        use crate::audio::SpeakerArrangement;
        unsafe {
            let read = |dir: i32| -> Vec<SpeakerArrangement> {
                let count = self.component.getBusCount(kAudio as i32, dir);
                (0..count)
                    .map(|idx| {
                        let mut arr: u64 = 0;
                        self.processor.getBusArrangement(dir, idx, &mut arr);
                        SpeakerArrangement::from_raw(arr)
                    })
                    .collect()
            };
            Ok(crate::audio::BusArrangements {
                inputs: read(kInput as i32),
                outputs: read(kOutput as i32),
            })
        }
    }

    fn set_bus_arrangements(
        &mut self,
        inputs: &[crate::audio::SpeakerArrangement],
        outputs: &[crate::audio::SpeakerArrangement],
    ) -> Result<()> {
        if self.is_processing {
            return Err(Error::Other(
                "cannot set bus arrangements while processing".to_string(),
            ));
        }
        let mut in_raw: Vec<u64> = inputs.iter().map(|a| a.raw()).collect();
        let mut out_raw: Vec<u64> = outputs.iter().map(|a| a.raw()).collect();
        unsafe {
            // VST3 requires the component inactive for setBusArrangements + setupProcessing.
            let was_active = self.is_active;
            if was_active {
                let result = self.set_component_active(false);
                if result != kResultOk && result != kResultTrue {
                    return Err(Error::Other(format!(
                        "Failed to deactivate before set_bus_arrangements: {result:#x}"
                    )));
                }
                self.is_active = false;
            }

            let arrangement_result = self.processor.setBusArrangements(
                in_raw.as_mut_ptr(),
                in_raw.len() as i32,
                out_raw.as_mut_ptr(),
                out_raw.len() as i32,
            );
            if arrangement_result == kResultFalse {
                if was_active {
                    let result = self.set_component_active(true);
                    self.is_active = result == kResultOk;
                }
                return Err(Error::Other(
                    "plugin declined the requested bus arrangements".to_string(),
                ));
            }
            if arrangement_result != kResultOk && arrangement_result != kResultTrue {
                if was_active {
                    let result = self.set_component_active(true);
                    self.is_active = result == kResultOk;
                }
                return Err(Error::InterfaceError(format!(
                    "setBusArrangements failed: {arrangement_result:#x}"
                )));
            }

            // Plugins such as iPlug2 recreate their audio bus list inside `setBusArrangements`,
            // clearing `isActive` on every bus. Re-apply our active audio bus state while the
            // component is still inactive, before `setupProcessing`.
            self.reapply_audio_bus_activation()?;

            self.setup_processing()?;

            if was_active {
                let result = self.set_component_active(true);
                if result != kResultOk {
                    return Err(Error::Other(format!(
                        "Failed to reactivate after set_bus_arrangements: {:#x}",
                        result
                    )));
                }
                self.is_active = true;
            }
        }
        self.sync_cached_live_metadata();
        Ok(())
    }

    fn set_bus_active(
        &mut self,
        media_type: crate::audio::MediaType,
        direction: crate::audio::BusDirection,
        bus_index: i32,
        active: bool,
    ) -> Result<()> {
        use crate::audio::{BusDirection, MediaType};
        if self.is_processing {
            return Err(Error::Other(
                "cannot activate a bus while processing".to_string(),
            ));
        }
        // VST3 bus activation requires the component inactive (it's a setup-time operation).
        let media = match media_type {
            MediaType::Audio => kAudio as i32,
            MediaType::Event => kEvent as i32,
        };
        let dir = match direction {
            BusDirection::Input => kInput as i32,
            BusDirection::Output => kOutput as i32,
        };
        unsafe {
            let count = self.component.getBusCount(media, dir);
            if bus_index < 0 || bus_index >= count {
                return Err(Error::InvalidParameter(format!(
                    "bus index {bus_index} out of range for {media_type:?} {direction:?} \
                     bus (count {count})"
                )));
            }

            let was_active = self.is_active;
            if was_active {
                let result = self.set_component_active(false);
                if result != kResultOk && result != kResultTrue {
                    return Err(Error::Other(format!(
                        "Failed to deactivate before set_bus_active: {result:#x}"
                    )));
                }
                self.is_active = false;
            }

            let result = self
                .component
                .activateBus(media, dir, bus_index, active as u8);

            let update_result = if result == kResultOk {
                let states = match (media_type, direction) {
                    (MediaType::Audio, BusDirection::Input) => {
                        &mut self.bus_activation.audio_inputs
                    }
                    (MediaType::Audio, BusDirection::Output) => {
                        &mut self.bus_activation.audio_outputs
                    }
                    (MediaType::Event, BusDirection::Input) => {
                        &mut self.bus_activation.event_inputs
                    }
                    (MediaType::Event, BusDirection::Output) => {
                        &mut self.bus_activation.event_outputs
                    }
                };
                let needed = count.max(0) as usize;
                if states.len() < needed {
                    states.resize(needed, false);
                }
                if let Some(state) = states.get_mut(bus_index as usize) {
                    *state = active;
                }
                if media_type == MediaType::Audio && self.applied_setup.is_some() {
                    self.create_process_data()
                } else {
                    Ok(())
                }
            } else {
                Err(Error::Other(format!(
                    "activateBus failed for {media_type:?} {direction:?} bus {bus_index}: \
                     {result:#x}"
                )))
            };

            if was_active {
                let reactivate = self.set_component_active(true);
                if reactivate != kResultOk {
                    return Err(Error::Other(format!(
                        "Failed to reactivate after set_bus_active: {reactivate:#x}"
                    )));
                }
                self.is_active = true;
            }

            update_result?;
        }
        self.sync_cached_live_metadata();
        Ok(())
    }

    fn send_midi_event(&mut self, event: MidiEvent) -> Result<()> {
        self.send_midi_event_at(event, 0)
    }

    fn send_midi_event_at(&mut self, event: MidiEvent, sample_offset: i32) -> Result<()> {
        // Floor to non-negative (the VST3 SDK treats a negative sampleOffset as undefined);
        // `process()` additionally clamps queued offsets to the actual block length.
        let sample_offset = sample_offset.max(0);
        match event {
            MidiEvent::NoteOn {
                channel,
                note,
                velocity,
            } => self.note_tracker.send_ordinary_note_on(
                &self.input_events,
                channel,
                note,
                velocity,
                0.0,
                sample_offset,
            ),
            MidiEvent::NoteOff {
                channel,
                note,
                velocity,
            } => self.note_tracker.send_ordinary_note_off(
                &self.input_events,
                channel,
                note,
                velocity,
                sample_offset,
            ),
            MidiEvent::ControlChange {
                channel,
                controller,
                value,
            } => self.queue_mapped_midi_controller(
                channel,
                controller as u16,
                value as f64 / 127.0,
                sample_offset,
            ),
            MidiEvent::PitchBend { channel, value } => self.queue_mapped_midi_controller(
                channel,
                ControllerNumbers_::kPitchBend as u16,
                value as f64 / 16_383.0,
                sample_offset,
            ),
            MidiEvent::ChannelAftertouch { channel, pressure } => self
                .queue_mapped_midi_controller(
                    channel,
                    ControllerNumbers_::kAfterTouch as u16,
                    pressure as f64 / 127.0,
                    sample_offset,
                ),
            MidiEvent::PolyAftertouch {
                channel,
                note,
                pressure,
            } => {
                if !self.note_tracker.flush_releases(&self.input_events)
                    || self.note_tracker.pending_panic_cc_reset
                {
                    return Err(Error::MidiQueueFull);
                }
                let event = PluginEvent {
                    bus_index: 0,
                    sample_offset,
                    ppq_position: 0.0,
                    flags: Event_::EventFlags_::kIsLive as u16,
                    data: crate::midi::PluginEventData::PolyPressure {
                        channel: channel.as_index() as i16,
                        pitch: note as i16,
                        pressure: f32::from(pressure) / 127.0,
                        note_id: -1,
                    },
                };
                if !self.input_events.add_event(event) {
                    return Err(Error::MidiQueueFull);
                }
                Ok(())
            }
            MidiEvent::ProgramChange { channel, program } => {
                // Prefer the channel-aware IMidiMapping route. Multi-timbral instruments
                // commonly expose kCtrlProgramChange there without publishing their patch
                // banks through IUnitInfo (OsTIrus is one example).
                self.service_control_thread_caches();
                let controller = ControllerNumbers_::kCtrlProgramChange as u16;
                if self
                    .midi_mapping_cache
                    .get(0, channel.as_index() as i16, controller)
                    .is_some()
                {
                    return self.queue_mapped_midi_controller(
                        channel,
                        controller,
                        program as f64 / 127.0,
                        sample_offset,
                    );
                }

                // Otherwise use the root unit's IUnitInfo program-change parameter. A MIDI
                // channel cannot be mapped to a unit generically, so this compatibility path
                // targets the conventional root unit regardless of channel.
                if let Some(mapping) = self.cached_program_change(0) {
                    let index = program as i32;
                    if index < mapping.program_count {
                        let value = if mapping.program_count > 1 {
                            index as f64 / (mapping.program_count - 1) as f64
                        } else {
                            0.0
                        };
                        self.queue_processor_parameter_at(mapping.param_id, value, sample_offset)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn send_midi_note_tuned_at(
        &mut self,
        note: u8,
        velocity: u8,
        channel: MidiChannel,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<()> {
        self.note_tracker.send_ordinary_note_on(
            &self.input_events,
            channel,
            note,
            velocity,
            tuning_cents,
            sample_offset.max(0),
        )
    }

    fn send_plugin_event(&mut self, event: PluginEvent) -> Result<()> {
        if !self.note_tracker.flush_releases(&self.input_events)
            || self.note_tracker.pending_panic_cc_reset
        {
            return Err(Error::MidiQueueFull);
        }
        if !self.input_events.add_event(event) {
            return Err(Error::MidiQueueFull);
        }
        Ok(())
    }

    fn reserve_sysex(&mut self, messages: usize, bytes: usize) -> Result<()> {
        self.input_events.reserve_payloads(messages, bytes);
        Ok(())
    }

    fn reserve_input_parameters(&mut self, queues: usize, points: usize) -> Result<()> {
        self.input_param_changes.reserve_bounded(queues, points);
        Ok(())
    }

    fn input_parameter_refusals(&self) -> u64 {
        self.input_param_changes.refused()
    }

    fn dropped_parameter_changes(&self) -> u64 {
        self.dropped_param_changes
    }

    fn reserve_output_parameters(&mut self, queues: usize, points: usize) -> Result<()> {
        self.output_param_changes.reserve_bounded(queues, points);
        Ok(())
    }

    fn output_parameter_refusals(&self) -> u64 {
        self.output_param_changes.refused()
    }

    fn service_controller_feedback(&self) -> usize {
        self.deliver_controller_feedback()
    }

    fn drain_output_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.control
            .param_mirror
            .drain_processor_output_for_observer()
    }

    fn drain_parameter_mirror(&self, source: ParameterFeedbackSource) -> Vec<ParameterMirrorEntry> {
        self.control.param_mirror.drain_source(source)
    }

    fn latest_parameter_value(&self, id: u32) -> Option<ParameterMirrorEntry> {
        self.control.param_mirror.latest(id)
    }

    fn latest_parameter_value_for(
        &self,
        source: ParameterFeedbackSource,
        id: u32,
    ) -> Option<ParameterMirrorEntry> {
        self.control.param_mirror.latest_for(source, id)
    }

    fn parameter_mirror_stats(&self) -> ParameterMirrorStats {
        self.control.param_mirror.stats()
    }

    fn capture_parameter_edits(&mut self, capacity: usize) -> Result<()> {
        // A replacement, not a `reserve` on top: a host shrinking the buffer gets what it asked.
        self.heard_edits = Vec::with_capacity(capacity);
        Ok(())
    }

    fn drain_heard_parameter_edits(
        &mut self,
        each: &mut dyn FnMut(i32, &crate::plugin::ParameterEdit),
    ) -> usize {
        let drained = self.heard_edits.len();
        for (offset, edit) in self.heard_edits.drain(..) {
            each(offset, &edit);
        }
        drained
    }

    fn parameter_edit_refusals(&self) -> u64 {
        self.component_handler
            .as_ref()
            .map_or(0, |handler| handler.edit_refusals())
    }

    fn control_link(&self) -> Option<crate::plugin::ControlLink> {
        Some(crate::plugin::ControlLink::new(Arc::clone(&self.control)))
    }

    fn send_sysex_from_slice_at(&mut self, bytes: &[u8], sample_offset: i32) -> bool {
        if !self.note_tracker.flush_releases(&self.input_events)
            || self.note_tracker.pending_panic_cc_reset
        {
            return false;
        }
        self.input_events
            .add_data_from_slice(0, sample_offset.max(0), 0, bytes)
    }

    fn start_processing(&mut self) -> Result<()> {
        unsafe {
            // The configuration may have moved since the last setup (`set_audio_config` after
            // load, or a device change), and a plugin sizes its DSP buffers when it goes active,
            // from the ProcessSetup it was last given. So apply a changed configuration the way
            // `reconfigure` does — deactivate, set up, reactivate — rather than calling
            // setupProcessing on a running component, which VST3 forbids. An unchanged
            // configuration needs no setup at all: the plugin still has it.
            if self.applied_setup != Some(self.current_setup()) {
                if self.is_active {
                    let result = self.set_component_active(false);
                    if result != kResultOk && result != kResultTrue {
                        return Err(Error::Other(format!(
                            "Failed to deactivate before re-setup: {result:#x}"
                        )));
                    }
                    self.is_active = false;
                }
                self.setup_processing()?;
            }

            if !self.is_active {
                self.activate()?;
            }

            // Start processing. `setProcessing` is an optional notification — a plugin
            // may return kNotImplemented (e.g. u-he), which is not an error: it simply
            // doesn't need the start/stop signal and still processes audio normally.
            let result = self.processor.setProcessing(1);
            if result != kResultOk && result != kNotImplemented {
                return Err(Error::Other(format!(
                    "Failed to start processing: {:#x}",
                    result
                )));
            }

            self.set_processing_flag(true);
            log::debug!("Plugin processing started successfully");
            Ok(())
        }
    }

    fn stop_processing(&mut self) -> Result<()> {
        unsafe {
            if self.is_processing {
                self.processor.setProcessing(0);
                self.set_processing_flag(false);
            }

            if self.is_active {
                let result = self.set_component_active(false);
                if result != kResultOk && result != kResultTrue {
                    return Err(Error::Other(format!(
                        "Failed to deactivate component in stop_processing: {result:#x}"
                    )));
                }
                self.is_active = false;
            }

            // Nothing can still be sounding, so clear all tracked note-ons, pending releases,
            // and stale queued input events.
            self.note_tracker.clear();
            self.input_events.clear();

            Ok(())
        }
    }

    fn reset_processing(&mut self) -> Result<()> {
        // Clear tracked release obligations and stale input events without touching
        // `IComponent::setActive` (which is control-thread-only per the VST3 spec).
        self.note_tracker.clear();
        self.input_events.clear();
        if !self.is_processing {
            return Ok(());
        }
        unsafe {
            let stop_res = self.processor.setProcessing(0);
            if stop_res != kResultOk && stop_res != kNotImplemented {
                self.set_processing_flag(false);
                return Err(Error::ProcessFailed(stop_res));
            }
            let start_res = self.processor.setProcessing(1);
            if start_res != kResultOk && start_res != kNotImplemented {
                self.set_processing_flag(false);
                return Err(Error::ProcessFailed(start_res));
            }
        }
        Ok(())
    }

    fn pending_note_releases(&self) -> usize {
        self.note_tracker.pending_release_count()
    }

    fn has_editor(&self) -> bool {
        self.info.has_gui || self.control.has_editor()
    }

    fn open_editor(&mut self, parent: *mut std::ffi::c_void) -> Result<()> {
        let result = self.control.open_editor(parent);
        self.info.has_gui = self.control.editor_capability() == EditorCapability::Supported;
        result
    }

    fn close_editor(&mut self) -> Result<()> {
        self.control.close_editor()
    }

    #[cfg(target_os = "linux")]
    fn service_run_loop(&mut self) {
        service_editor_run_loop(&self.run_loop);
    }

    fn get_editor_size(&self) -> Result<(i32, i32)> {
        if let Some(size) = self.control.open_editor_size() {
            return size;
        }

        if self.editor_probe_policy == EditorProbePolicy::Lazy {
            return Err(Error::Other(
                "editor is not open; speculative editor size probing is disabled under \
                 EditorProbePolicy::Lazy (open the editor and query attached_editor_size)"
                    .to_string(),
            ));
        }

        if let Some(ref controller) = self.controller {
            unsafe {
                // Create a temporary view to get size
                let view_type = c"editor".as_ptr();
                let view_ptr = controller.createView(view_type);
                if view_ptr.is_null() {
                    return Err(Error::Other(
                        "Failed to create view for size query".to_string(),
                    ));
                }

                let view = ComPtr::<IPlugView>::from_raw(view_ptr)
                    .ok_or_else(|| Error::Other("Failed to wrap plug view".to_string()))?;

                // Get view size
                let mut view_rect = ViewRect {
                    left: 0,
                    top: 0,
                    right: 400,
                    bottom: 300,
                };

                let result = view.getSize(&mut view_rect);

                // Released when `view` drops; do not call `removed()` — it pairs with
                // `attached()`, which this probe never calls.

                if result == kResultOk {
                    view_rect_size(&view_rect)
                } else {
                    Ok((800, 600)) // Default size
                }
            }
        } else {
            Err(Error::Other("No controller available".to_string()))
        }
    }

    fn is_editor_open(&self) -> bool {
        self.control.editor.is_open()
    }

    fn attached_editor_size(&self) -> Result<Option<(i32, i32)>> {
        self.control
            .editor
            .with_view(|view| unsafe {
                let mut view_rect = ViewRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if view.getSize(&mut view_rect) != kResultOk {
                    return Err(Error::Other(
                        "Failed to query attached editor size".to_string(),
                    ));
                }
                view_rect_size(&view_rect).map(Some)
            })
            .unwrap_or(Ok(None))
    }

    fn attached_editor_can_resize(&self) -> Option<bool> {
        self.control
            .editor
            .with_view(|view| unsafe { view.canResize() == kResultTrue })
    }

    fn editor_can_resize(&self) -> bool {
        unsafe {
            if let Some(can) = self
                .control
                .editor
                .with_view(|view| view.canResize() == kResultTrue)
            {
                return can;
            }

            if self.editor_probe_policy == EditorProbePolicy::Lazy {
                return false;
            }

            let Some(controller) = self.controller.as_ref() else {
                return false;
            };
            let view_ptr = controller.createView(c"editor".as_ptr());
            let Some(view) = ComPtr::<IPlugView>::from_raw(view_ptr) else {
                return false;
            };
            view.canResize() == kResultTrue
        }
    }

    fn resize_editor(&mut self, width: i32, height: i32) -> Result<(i32, i32)> {
        if width <= 0 || height <= 0 {
            return Err(Error::Other(
                "editor dimensions must be greater than zero".to_string(),
            ));
        }
        self.control
            .editor
            .with_view(|view| unsafe { resize_view(view, width, height) })
            .ok_or_else(|| Error::Other("Plugin editor is not open".to_string()))?
    }

    fn set_editor_scale_factor(&mut self, factor: f32) -> Result<bool> {
        if !factor.is_finite() || factor <= 0.0 {
            return Err(Error::Other(
                "editor scale factor must be finite and greater than zero".to_string(),
            ));
        }
        self.control.set_editor_scale_factor(factor)
    }

    fn get_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.get_parameter_changes()
    }

    fn take_parameter_edits(&mut self) -> Vec<crate::plugin::ParameterEdit> {
        self.service_control_thread_caches();
        self.component_handler
            .as_ref()
            .map(|h| h.take_parameter_edits())
            .unwrap_or_default()
    }

    fn take_host_notifications(&mut self) -> Vec<crate::plugin::HostNotification> {
        // The control link drains the same queue, so either drain sees every request once, and
        // either leaves its unit-cache mark for `service_control_thread_caches`.
        let notifications = self.control.take_host_notifications();
        self.service_control_thread_caches();
        notifications
    }

    fn take_data_exchange_blocks(&mut self) -> Vec<crate::plugin::DataExchangeBlock> {
        self._host_app.take_data_exchange_blocks()
    }

    fn execute_context_menu_item(&mut self, menu_id: u64, item_id: u32) -> Result<()> {
        self.component_handler
            .as_ref()
            .ok_or_else(|| Error::Other("component handler is unavailable".to_string()))?
            .execute_context_menu_item(menu_id, item_id)
    }

    fn dismiss_context_menu(&mut self, menu_id: u64) -> Result<()> {
        self.component_handler
            .as_ref()
            .ok_or_else(|| Error::Other("component handler is unavailable".to_string()))?
            .dismiss_context_menu(menu_id)
    }

    fn take_restart_flags(&mut self) -> crate::plugin::RestartFlags {
        // The control link takes the same word, so each flag is taken by one or the other, and
        // either marks the tables it leaves stale.
        let flags = self.control.take_restart_flags();
        self.service_control_thread_caches();
        flags
    }

    fn defer_cache_rebuilds(&mut self) {
        self.defer_cache_rebuilds = true;
    }

    fn take_cache_rebuild(&mut self) -> Option<CacheRebuild> {
        self.take_stale_tables()
    }

    fn install_caches(&mut self, built: BuiltCaches) -> ReplacedCaches {
        self.install_built_tables(built)
    }

    fn service_host_requests(&mut self) -> Result<crate::plugin::RestartFlags> {
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(
                "restart requests must be serviced on the plugin control thread".to_string(),
            ));
        }

        // Messages the plugin sent between its halves from another thread. Delivered first:
        // a controller often answers one with `restartComponent` (LSP Plugins reports its
        // latency this way), and the flags read below should include that answer.
        if let Some(connection) = &self.connection {
            connection.deliver_queued();
        }
        // Pump foreground VST3 Data Exchange blocks with a bounded per-tick budget and without
        // diagnostic-copy overhead; delivered before reading restart flags so any restart raised
        // by a receiver callback is observed on the same tick.
        let _ = self._host_app.service_data_exchange();
        let _ = self.deliver_controller_feedback();

        for _ in 0..self.live_controllers.capacity() {
            let Some((channel, controller)) = self.live_controllers.pop() else {
                break;
            };
            let _ = self.notify_live_midi_controller(0, channel, controller)?;
        }
        let flags = self.take_restart_flags();
        // A control link that took a latency or IO restart reported it itself and left it here
        // to apply; it is applied, and not reported a second time.
        let act = crate::plugin::RestartFlags::from_bits(
            flags.bits() | self.control.take_lifecycle_restarts(),
        );
        if !act.latency_changed() && !act.io_changed() {
            if flags.io_titles_changed() || flags.prefetchable_support_changed() {
                self.sync_cached_live_metadata();
            }
            return Ok(flags);
        }

        unsafe {
            let was_processing = self.is_processing;
            let was_active = self.is_active;

            if was_processing {
                let result = self.processor.setProcessing(0);
                if result != kResultOk && result != kNotImplemented {
                    return Err(Error::Other(format!(
                        "failed to suspend processing for restartComponent: {result:#x}"
                    )));
                }
                self.set_processing_flag(false);
            }

            if was_active {
                let result = self.set_component_active(false);
                if result != kResultOk {
                    if was_processing {
                        let resume = self.processor.setProcessing(1);
                        self.set_processing_flag(resume == kResultOk || resume == kNotImplemented);
                    }
                    return Err(Error::Other(format!(
                        "failed to deactivate for restartComponent: {result:#x}"
                    )));
                }
                self.is_active = false;
            }

            let apply_result = if act.io_changed() {
                self.negotiate_default_bus_arrangements()
                    .and_then(|()| Self::activate_default_buses(&self.component))
                    .and_then(|activation| {
                        self.bus_activation = activation;
                        self.setup_processing()
                    })
            } else {
                Ok(())
            };

            self.latency = self.processor.getLatencySamples();
            self.tail = self.processor.getTailSamples();
            let reactivate_result = if was_active { self.activate() } else { Ok(()) };

            let resume_result = if was_processing && reactivate_result.is_ok() {
                let result = self.processor.setProcessing(1);
                if result == kResultOk || result == kNotImplemented {
                    self.set_processing_flag(true);
                    Ok(())
                } else {
                    Err(Error::Other(format!(
                        "failed to resume processing after restartComponent: {result:#x}"
                    )))
                }
            } else {
                Ok(())
            };

            apply_result?;
            reactivate_result?;
            resume_result?;
        }

        self.sync_cached_live_metadata();
        Ok(flags)
    }

    fn take_output_events(&self) -> Vec<PluginEvent> {
        let mut out = Vec::new();
        while let Some(event) = self.output_events_owned.pop() {
            out.push(event);
        }
        out
    }

    fn output_midi_handle(&self) -> Option<crate::plugin::OutputMidiConsumer> {
        Some(crate::plugin::OutputMidiConsumer::from_queue(
            self.output_events_owned.clone(),
        ))
    }

    fn output_event_handle(&self) -> Option<crate::plugin::OutputEventConsumer> {
        Some(crate::plugin::OutputEventConsumer::from_queue(
            self.output_events_owned.clone(),
        ))
    }

    fn take_editor_resize_request(&self) -> Option<(i32, i32)> {
        self.control.editor.take_resize_request()
    }

    fn latency_samples(&self) -> u32 {
        self.latency
    }

    fn tail_samples(&self) -> u32 {
        self.tail
    }

    fn midi_cc_to_parameter(&self, bus: i32, channel: i16, cc: u16) -> Option<u32> {
        self.midi_mapping_cache.get(bus, channel, cc)
    }

    fn program_change_parameter(&self, unit_id: i32) -> Option<(u32, i32)> {
        self.cached_program_change(unit_id)
            .map(|mapping| (mapping.param_id, mapping.program_count))
    }

    fn note_on(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        self.note_on_tuned(channel, note, velocity, 0.0, sample_offset)
    }

    fn note_on_tuned(
        &mut self,
        channel: MidiChannel,
        note: u8,
        velocity: u8,
        tuning_cents: f32,
        sample_offset: i32,
    ) -> Result<crate::midi::NoteId> {
        self.note_tracker.note_on_tuned(
            &self.input_events,
            channel,
            note,
            velocity,
            tuning_cents,
            sample_offset,
        )
    }

    fn note_off(&mut self, id: crate::midi::NoteId, sample_offset: i32) -> Result<()> {
        self.note_tracker
            .note_off(&self.input_events, id, sample_offset)
    }

    fn send_note_expression(
        &mut self,
        id: crate::midi::NoteId,
        kind: crate::midi::NoteExpressionType,
        value: f64,
        sample_offset: i32,
    ) -> Result<()> {
        if !self.note_tracker.flush_releases(&self.input_events)
            || self.note_tracker.pending_panic_cc_reset
        {
            return Err(Error::MidiQueueFull);
        }
        let event = PluginEvent {
            bus_index: 0,
            sample_offset: sample_offset.max(0),
            ppq_position: 0.0,
            flags: Event_::EventFlags_::kIsLive as u16,
            data: crate::midi::PluginEventData::NoteExpressionValue {
                type_id: kind.type_id(),
                note_id: id.0,
                value: value.clamp(0.0, 1.0),
            },
        };
        if !self.input_events.add_event(event) {
            return Err(Error::MidiQueueFull);
        }
        Ok(())
    }

    fn note_expressions(
        &self,
        bus: i32,
        channel: i16,
    ) -> Result<Vec<crate::midi::NoteExpressionInfo>> {
        use crate::midi::{NoteExpressionInfo, NoteExpressionType};
        let Some(ctrl) = self
            .controller
            .as_ref()
            .and_then(|c| c.cast::<INoteExpressionController>())
        else {
            return Ok(Vec::new());
        };
        unsafe {
            let count = ctrl.getNoteExpressionCount(bus, channel);
            let mut out = Vec::with_capacity(count.max(0) as usize);
            for i in 0..count {
                let mut info: NoteExpressionTypeInfo = std::mem::zeroed();
                if ctrl.getNoteExpressionInfo(bus, channel, i, &mut info) == kResultOk {
                    use NoteExpressionTypeInfo_::NoteExpressionTypeFlags_ as Flags;
                    let flags = info.flags;
                    out.push(NoteExpressionInfo {
                        kind: NoteExpressionType::from_type_id(info.typeId),
                        title: crate::internal::utils::vst_string_to_string(&info.title),
                        short_title: crate::internal::utils::vst_string_to_string(&info.shortTitle),
                        units: crate::internal::utils::vst_string_to_string(&info.units),
                        default_value: info.valueDesc.defaultValue,
                        min: info.valueDesc.minimum,
                        max: info.valueDesc.maximum,
                        step_count: info.valueDesc.stepCount,
                        is_bipolar: flags & Flags::kIsBipolar as i32 != 0,
                        is_one_shot: flags & Flags::kIsOneShot as i32 != 0,
                        is_absolute: flags & Flags::kIsAbsolute as i32 != 0,
                    });
                }
            }
            Ok(out)
        }
    }

    fn get_units(&self) -> Result<Vec<crate::plugin::PluginUnit>> {
        use crate::plugin::PluginUnit;
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(
                "unit metadata must be queried on the plugin control thread".to_string(),
            ));
        }
        if let Some(units) = fresh_cached_units(&self.control, &self.unit_cache) {
            return Ok(units);
        }
        let Some(ref controller) = self.controller else {
            return Ok(Vec::new());
        };
        // IUnitInfo is optional; plugins without it (no units/program lists) return empty.
        let Some(unit_info) = controller.cast::<IUnitInfo>() else {
            return Ok(Vec::new());
        };
        unsafe {
            // First resolve program lists (id -> program names and attributes), then attach
            // to units.
            type Attributes = Vec<Vec<(String, String)>>;
            let mut lists: std::collections::HashMap<i32, (Vec<String>, Attributes)> =
                std::collections::HashMap::new();
            let attribute_ids: Vec<std::ffi::CString> = crate::plugin::PROGRAM_ATTRIBUTES
                .iter()
                .map(|id| std::ffi::CString::new(*id).expect("no NUL in an attribute id"))
                .collect();
            let list_count = unit_info.getProgramListCount();
            for i in 0..list_count {
                let mut pl: ProgramListInfo = std::mem::zeroed();
                if unit_info.getProgramListInfo(i, &mut pl) != kResultOk {
                    continue;
                }
                let mut programs = Vec::with_capacity(pl.programCount.max(0) as usize);
                let mut attributes = Vec::with_capacity(pl.programCount.max(0) as usize);
                for p in 0..pl.programCount {
                    let mut name: String128 = std::mem::zeroed();
                    let s = if unit_info.getProgramName(pl.id, p, &mut name) == kResultOk {
                        crate::internal::utils::vst_string_to_string(&name)
                    } else {
                        String::new()
                    };
                    programs.push(s);
                    let mut said = Vec::new();
                    for (id, c_id) in crate::plugin::PROGRAM_ATTRIBUTES.iter().zip(&attribute_ids) {
                        let mut value: String128 = std::mem::zeroed();
                        if unit_info.getProgramInfo(pl.id, p, c_id.as_ptr(), &mut value)
                            == kResultOk
                        {
                            let value = crate::internal::utils::vst_string_to_string(&value);
                            if !value.is_empty() {
                                said.push(((*id).to_string(), value));
                            }
                        }
                    }
                    attributes.push(said);
                }
                lists.insert(pl.id, (programs, attributes));
            }

            let unit_count = unit_info.getUnitCount();
            let mut units = Vec::with_capacity(unit_count.max(0) as usize);
            for i in 0..unit_count {
                let mut ui: UnitInfo = std::mem::zeroed();
                if unit_info.getUnitInfo(i, &mut ui) != kResultOk {
                    continue;
                }
                let (programs, program_attributes) =
                    lists.get(&ui.programListId).cloned().unwrap_or_default();
                units.push(PluginUnit {
                    id: ui.id,
                    parent_id: ui.parentUnitId,
                    name: crate::internal::utils::vst_string_to_string(&ui.name),
                    program_list_id: (ui.programListId >= 0).then_some(ui.programListId),
                    programs,
                    program_attributes,
                });
            }
            *self
                .unit_cache
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(units.clone());
            Ok(units)
        }
    }

    fn select_program(&mut self, unit_id: i32, program_index: i32) -> Result<()> {
        self.service_control_thread_caches();
        if self.cached_program_change(unit_id).is_none()
            && thread::current().id() == self.control_thread
        {
            self.controller_tables_changed(DirtyCaches::PROGRAM_CHANGE);
        }
        let mapping = self.cached_program_change(unit_id).ok_or_else(|| {
            Error::InvalidParameter(format!(
                "unknown unit {unit_id} or no program-change parameter"
            ))
        })?;
        let param_id = mapping.param_id;
        let program_count = mapping.program_count;
        if program_index < 0 || program_index >= program_count {
            return Err(Error::InvalidParameter(format!(
                "program index {program_index} out of range for unit {unit_id} \
                 ({program_count} programs)"
            )));
        }
        // VST3 maps a discrete program list onto the program-change parameter's normalized
        // 0..1 range: index N of a count-C list is N / (C-1). A single-program list maps to 0.
        let normalized = if program_count > 1 {
            program_index as f64 / (program_count - 1) as f64
        } else {
            0.0
        };
        // Drive both halves (controller for display, processor queue for the DSP), exactly as
        // set_parameter does — a program change is just a parameter change in VST3.
        self.set_parameter_at(param_id, normalized, 0)
    }

    fn selected_unit(&self) -> Result<Option<i32>> {
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(
                "selected unit must be queried on the plugin control thread".to_string(),
            ));
        }
        let Some(unit_info) = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IUnitInfo>())
        else {
            return Ok(None);
        };
        let unit_id = unsafe { unit_info.getSelectedUnit() };
        Ok((unit_id >= 0).then_some(unit_id))
    }

    fn select_unit(&mut self, unit_id: i32) -> Result<()> {
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(
                "unit selection must run on the plugin control thread".to_string(),
            ));
        }
        let unit_info = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IUnitInfo>())
            .ok_or_else(|| Error::Other("plugin does not implement IUnitInfo".to_string()))?;
        let result = unsafe { unit_info.selectUnit(unit_id) };
        if result == kResultOk {
            Ok(())
        } else {
            Err(Error::InvalidParameter(format!(
                "plugin rejected unit {unit_id}: {result:#x}"
            )))
        }
    }

    fn program_pitch_names(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Vec<crate::plugin::ProgramPitchName>> {
        if program_index < 0 {
            return Err(Error::InvalidParameter(format!(
                "program index must be non-negative, got {program_index}"
            )));
        }
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(
                "program pitch names must be queried on the plugin control thread".to_string(),
            ));
        }
        let Some(unit_info) = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IUnitInfo>())
        else {
            return Ok(Vec::new());
        };
        unsafe {
            if unit_info.hasProgramPitchNames(program_list_id, program_index) != kResultTrue {
                return Ok(Vec::new());
            }
            let mut names = Vec::new();
            for midi_pitch in 0_i16..=127 {
                let mut name: String128 = std::mem::zeroed();
                if unit_info.getProgramPitchName(
                    program_list_id,
                    program_index,
                    midi_pitch,
                    &mut name,
                ) == kResultOk
                {
                    names.push(crate::plugin::ProgramPitchName {
                        midi_pitch,
                        name: crate::internal::utils::vst_string_to_string(&name),
                    });
                }
            }
            Ok(names)
        }
    }

    fn get_program_data(
        &self,
        program_list_id: i32,
        program_index: i32,
    ) -> Result<Option<Vec<u8>>> {
        if program_index < 0 {
            return Err(Error::InvalidParameter(format!(
                "program index must be non-negative, got {program_index}"
            )));
        }
        self.ensure_control_thread("program data read")?;
        let Some(data_interface) = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IProgramListData>())
        else {
            return Ok(None);
        };
        unsafe {
            if data_interface.programDataSupported(program_list_id) != kResultTrue {
                return Ok(None);
            }
            let stream = create_memory_stream_with_metadata(None, StreamStateType::TrackPreset);
            let stream_ptr = stream
                .as_com_ref::<IBStream>()
                .ok_or_else(|| Error::InterfaceError("failed to create IBStream".to_string()))?;
            let result =
                data_interface.getProgramData(program_list_id, program_index, stream_ptr.as_ptr());
            if result == kResultOk {
                Ok(Some(stream.to_vec()))
            } else {
                Err(Error::Other(format!(
                    "IProgramListData::getProgramData failed: {result:#x}"
                )))
            }
        }
    }

    fn set_program_data(
        &mut self,
        program_list_id: i32,
        program_index: i32,
        data: &[u8],
    ) -> Result<()> {
        if program_index < 0 {
            return Err(Error::InvalidParameter(format!(
                "program index must be non-negative, got {program_index}"
            )));
        }
        self.ensure_stream_size(data)?;
        self.ensure_control_thread("program data restore")?;
        let data_interface = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IProgramListData>())
            .ok_or_else(|| {
                Error::Other("plugin does not implement IProgramListData".to_string())
            })?;
        unsafe {
            if data_interface.programDataSupported(program_list_id) != kResultTrue {
                return Err(Error::Other(format!(
                    "plugin does not support data for program list {program_list_id}"
                )));
            }
            let stream = create_memory_stream_from_with_metadata(
                data.to_vec(),
                None,
                StreamStateType::TrackPreset,
            );
            let stream_ptr = stream
                .as_com_ref::<IBStream>()
                .ok_or_else(|| Error::InterfaceError("failed to create IBStream".to_string()))?;
            let result =
                data_interface.setProgramData(program_list_id, program_index, stream_ptr.as_ptr());
            if result == kResultOk {
                *self
                    .unit_cache
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = None;
                self.controller_tables_changed(DirtyCaches::PROGRAM_CHANGE);
                Ok(())
            } else {
                Err(Error::Other(format!(
                    "IProgramListData::setProgramData failed: {result:#x}"
                )))
            }
        }
    }

    fn get_unit_data(&self, unit_id: i32) -> Result<Option<Vec<u8>>> {
        self.ensure_control_thread("unit data read")?;
        let Some(data_interface) = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IUnitData>())
        else {
            return Ok(None);
        };
        unsafe {
            if data_interface.unitDataSupported(unit_id) != kResultTrue {
                return Ok(None);
            }
            let stream = create_memory_stream_with_metadata(None, StreamStateType::TrackPreset);
            let stream_ptr = stream
                .as_com_ref::<IBStream>()
                .ok_or_else(|| Error::InterfaceError("failed to create IBStream".to_string()))?;
            let result = data_interface.getUnitData(unit_id, stream_ptr.as_ptr());
            if result == kResultOk {
                Ok(Some(stream.to_vec()))
            } else {
                Err(Error::Other(format!(
                    "IUnitData::getUnitData failed: {result:#x}"
                )))
            }
        }
    }

    fn set_unit_data(&mut self, unit_id: i32, data: &[u8]) -> Result<()> {
        self.ensure_stream_size(data)?;
        self.ensure_control_thread("unit data restore")?;
        let data_interface = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IUnitData>())
            .ok_or_else(|| Error::Other("plugin does not implement IUnitData".to_string()))?;
        unsafe {
            if data_interface.unitDataSupported(unit_id) != kResultTrue {
                return Err(Error::Other(format!(
                    "plugin does not support data for unit {unit_id}"
                )));
            }
            let stream = create_memory_stream_from_with_metadata(
                data.to_vec(),
                None,
                StreamStateType::TrackPreset,
            );
            let stream_ptr = stream
                .as_com_ref::<IBStream>()
                .ok_or_else(|| Error::InterfaceError("failed to create IBStream".to_string()))?;
            let result = data_interface.setUnitData(unit_id, stream_ptr.as_ptr());
            if result == kResultOk {
                *self
                    .unit_cache
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = None;
                self.controller_tables_changed(DirtyCaches::PROGRAM_CHANGE);
                Ok(())
            } else {
                Err(Error::Other(format!(
                    "IUnitData::setUnitData failed: {result:#x}"
                )))
            }
        }
    }

    fn begin_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.ensure_control_thread("host edit begin")?;
        let editing = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IEditControllerHostEditing>())
            .ok_or_else(|| {
                Error::Other("plugin does not implement IEditControllerHostEditing".to_string())
            })?;
        Self::check_controller_result(
            unsafe { editing.beginEditFromHost(parameter_id) },
            "IEditControllerHostEditing::beginEditFromHost",
        )
    }

    fn end_host_edit(&mut self, parameter_id: u32) -> Result<()> {
        self.ensure_control_thread("host edit end")?;
        let editing = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IEditControllerHostEditing>())
            .ok_or_else(|| {
                Error::Other("plugin does not implement IEditControllerHostEditing".to_string())
            })?;
        Self::check_controller_result(
            unsafe { editing.endEditFromHost(parameter_id) },
            "IEditControllerHostEditing::endEditFromHost",
        )
    }

    fn send_midi_learn(&mut self, bus: i32, channel: i16, controller: u16) -> Result<()> {
        if bus < 0 || !(0..16).contains(&i32::from(channel)) || controller > 129 {
            return Err(Error::InvalidParameter(format!(
                "invalid live MIDI controller address ({bus}, {channel}, {controller})"
            )));
        }
        self.ensure_control_thread("MIDI learn notification")?;
        let channel = MidiChannel::from_index(channel as u8)
            .ok_or_else(|| Error::InvalidParameter("invalid channel".into()))?;
        if self.notify_live_midi_controller(
            bus,
            channel,
            crate::midi::MidiController::Midi1(controller),
        )? {
            Ok(())
        } else {
            Err(Error::Other(
                "plugin declined MIDI learn or does not support it".into(),
            ))
        }
    }

    fn set_automation_state(&mut self, state: crate::plugin::AutomationState) -> Result<()> {
        use crate::plugin::AutomationState;
        self.ensure_control_thread("automation state update")?;
        let automation = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IAutomationState>())
            .ok_or_else(|| {
                Error::Other("plugin does not implement IAutomationState".to_string())
            })?;
        let state = match state {
            AutomationState::Off => IAutomationState_::AutomationStates_::kNoAutomation,
            AutomationState::Read => IAutomationState_::AutomationStates_::kReadState,
            AutomationState::Write => IAutomationState_::AutomationStates_::kWriteState,
            AutomationState::ReadWrite => IAutomationState_::AutomationStates_::kReadWriteState,
        };
        Self::check_controller_result(
            unsafe { automation.setAutomationState(state) },
            "IAutomationState::setAutomationState",
        )
    }

    fn remap_parameter_id(&self, old_plugin_uid: &str, old_param_id: u32) -> Result<Option<u32>> {
        let old_uid = crate::internal::utils::parse_class_uid(old_plugin_uid).ok_or_else(|| {
            Error::InvalidParameter(
                "plugin UID must contain exactly 32 hexadecimal characters".to_string(),
            )
        })?;
        self.ensure_control_thread("parameter id remapping")?;
        let Some(remapper) = self
            .controller
            .as_ref()
            .and_then(|controller| controller.cast::<IRemapParamID>())
        else {
            return Ok(None);
        };

        let mut new_param_id = 0;
        let result = unsafe {
            remapper.getCompatibleParamID(&old_uid as *const TUID, old_param_id, &mut new_param_id)
        };
        if result == kResultOk || result == kResultTrue {
            Ok(Some(new_param_id))
        } else if result == kResultFalse || result == kNotImplemented || result == kNoInterface {
            Ok(None)
        } else {
            Err(Error::InterfaceError(format!(
                "IRemapParamID::getCompatibleParamID failed: {result:#x}"
            )))
        }
    }

    fn midi_panic(&mut self) -> Result<()> {
        let notes_flushed = self.note_tracker.enqueue_panic_releases(&self.input_events);
        let ccs_flushed = self.flush_pending_panic_ccs();
        if notes_flushed && ccs_flushed {
            Ok(())
        } else {
            Err(Error::MidiQueueFull)
        }
    }

    fn output_channel_count(&self) -> usize {
        unsafe {
            let bus_count = self.component.getBusCount(kAudio as i32, kOutput as i32);
            let mut total = 0usize;
            for i in 0..bus_count {
                if !self
                    .bus_activation
                    .audio_outputs
                    .get(i as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    continue;
                }
                let mut info: BusInfo = std::mem::zeroed();
                if self
                    .component
                    .getBusInfo(kAudio as i32, kOutput as i32, i, &mut info)
                    == kResultOk
                {
                    total += info.channelCount.max(0) as usize;
                } else {
                    let mut arrangement = 0u64;
                    if self
                        .processor
                        .getBusArrangement(kOutput as i32, i, &mut arrangement)
                        == kResultOk
                    {
                        total += arrangement.count_ones() as usize;
                    }
                }
            }
            total
        }
    }

    fn save_state(&self) -> Result<Vec<u8>> {
        self.deliver_controller_feedback();
        let controller = self.controller.as_ref().filter(|_| !self.single_component);
        let (component, controller) = unsafe { read_state(&self.component, controller)? };
        encode_state_snapshot(&StateSnapshot {
            component,
            controller,
        })
    }

    fn load_state_with_context(&mut self, data: &[u8], context: &StateContext) -> Result<()> {
        let snapshot = decode_state_snapshot(data)?;
        let was_processing = self.is_processing;
        let was_active = self.is_active;

        unsafe {
            if was_processing {
                let result = self.processor.setProcessing(0);
                if result != kResultOk && result != kNotImplemented {
                    return Err(Error::Other(format!(
                        "Failed to stop processing before state restore: {result:#x}"
                    )));
                }
                self.set_processing_flag(false);
            }
            if was_active {
                let result = self.set_component_active(false);
                if result != kResultOk && result != kResultTrue {
                    if was_processing {
                        let resumed = self.processor.setProcessing(1);
                        self.set_processing_flag(
                            resumed == kResultOk || resumed == kNotImplemented,
                        );
                    }
                    return Err(Error::Other(format!(
                        "Failed to deactivate component before state restore: {result:#x}"
                    )));
                }
                self.is_active = false;
                self.note_tracker.clear();
                self.input_events.clear();
            }

            let apply_result = (|| -> Result<()> {
                // Advance the restore revision before applying state so any queued or late
                // pre-restore writes (deferred audio sync, editor drags, processor output) are
                // discarded instead of overwriting the restored state.
                let new_rev = self.control.param_mirror.advance_restore_revision();
                self.pending_param_changes.clear();
                self.input_param_changes.clear_all();
                self.output_param_changes.clear_all();
                if let Some(ref handler) = self.component_handler {
                    if let Ok(mut raw) = handler.parameter_changes.lock() {
                        let dropped = raw.len();
                        raw.clear();
                        for _ in 0..dropped {
                            self.control.param_mirror.count_stale_discard();
                        }
                    }
                }
                if let Ok(mut stash) = self.gui_param_changes_for_host.lock() {
                    stash.clear();
                }
                while let Some((_, _, rev)) = self.deferred_controller_sync.pop() {
                    if rev < new_rev {
                        self.control.param_mirror.count_stale_discard();
                    }
                }

                let comp_stream = create_state_restore_stream(snapshot.component.clone(), context);
                let comp_ptr = comp_stream.to_com_ptr::<IBStream>().ok_or_else(|| {
                    Error::InterfaceError("Failed to create component state stream".into())
                })?;
                let result = self.component.setState(comp_ptr.as_ptr());
                if result != kResultOk && result != kNotImplemented {
                    return Err(Error::Other(format!(
                        "Failed to restore component state (setState: {result:#x})"
                    )));
                }

                if !self.single_component {
                    if let Some(controller) = self.controller.as_ref() {
                        let stream =
                            create_state_restore_stream(snapshot.component.clone(), context);
                        let stream_ptr = stream.to_com_ptr::<IBStream>().ok_or_else(|| {
                            Error::InterfaceError(
                                "Failed to create controller component-state stream".into(),
                            )
                        })?;
                        let result = controller.setComponentState(stream_ptr.as_ptr());
                        if result != kResultOk && result != kNotImplemented {
                            return Err(Error::Other(format!(
                                "Failed to sync component state to controller \
                                 (setComponentState: {result:#x})"
                            )));
                        }
                    }
                }

                if !self.single_component {
                    if let (Some(controller), Some(controller_state)) =
                        (self.controller.as_ref(), snapshot.controller.as_ref())
                    {
                        let stream = create_state_restore_stream(controller_state.clone(), context);
                        let stream_ptr = stream.to_com_ptr::<IBStream>().ok_or_else(|| {
                            Error::InterfaceError("Failed to create controller state stream".into())
                        })?;
                        let result = controller.setState(stream_ptr.as_ptr());
                        if result != kResultOk && result != kNotImplemented {
                            return Err(Error::Other(format!(
                                "Failed to restore controller state (setState: {result:#x})"
                            )));
                        }
                    }
                }

                self.pending_param_changes.clear();
                self.input_param_changes.clear_all();
                let _ = self.refresh_parameter_mirror_from_controller();
                *self
                    .unit_cache
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = None;
                self.controller_tables_changed(DirtyCaches::BOTH);
                Ok(())
            })();

            let restore_result = (|| -> Result<()> {
                if was_active {
                    self.activate()?;
                }
                if was_processing {
                    let result = self.processor.setProcessing(1);
                    if result != kResultOk && result != kNotImplemented {
                        return Err(Error::Other(format!(
                            "Failed to resume processing after state restore: {result:#x}"
                        )));
                    }
                    self.set_processing_flag(true);
                }
                Ok(())
            })();

            match (apply_result, restore_result) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(apply), Ok(())) => Err(apply),
                (Ok(()), Err(restore)) => Err(restore),
                (Err(apply), Err(restore)) => Err(Error::Other(format!(
                    "{apply}; additionally failed to restore plugin lifecycle: {restore}"
                ))),
            }
        }
    }
}

/// Convert a raw VST3 `Event` (as a plugin emits into its output event list) into a safe
/// [`MidiEvent`]. Returns `None` for event types this library doesn't model.
#[cfg(test)]
#[allow(non_upper_case_globals)]
// kNoteOnEvent etc. are VST3 SDK constants
// SDK enum constants (event types, controller numbers) are generated as `i32` on some
// targets (Windows) and `u32` on others (macOS); the `u8` field casts are likewise needed
// where `c_char` is `i8`. We match the `u32` scrutinee against `<const> as u32` and allow
// the cast clippy flags as redundant on the targets where it already matches.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn event_to_midi(e: &Event) -> Option<MidiEvent> {
    unsafe {
        match e.r#type as u32 {
            t if t == kNoteOnEvent as u32 => {
                let n = &e.__field0.noteOn;
                Some(MidiEvent::NoteOn {
                    channel: MidiChannel::from_index(n.channel as u8)?,
                    note: (n.pitch.clamp(0, 127)) as u8,
                    velocity: (n.velocity * 127.0).round().clamp(0.0, 127.0) as u8,
                })
            }
            t if t == kNoteOffEvent as u32 => {
                let n = &e.__field0.noteOff;
                Some(MidiEvent::NoteOff {
                    channel: MidiChannel::from_index(n.channel as u8)?,
                    note: (n.pitch.clamp(0, 127)) as u8,
                    velocity: (n.velocity * 127.0).round().clamp(0.0, 127.0) as u8,
                })
            }
            t if t == kPolyPressureEvent as u32 => {
                let p = &e.__field0.polyPressure;
                Some(MidiEvent::PolyAftertouch {
                    channel: MidiChannel::from_index(p.channel as u8)?,
                    note: (p.pitch.clamp(0, 127)) as u8,
                    pressure: (p.pressure * 127.0).round().clamp(0.0, 127.0) as u8,
                })
            }
            t if t == kLegacyMIDICCOutEvent as u32 => {
                let c = &e.__field0.midiCCOut;
                let channel = MidiChannel::from_index(c.channel as u8)?;
                let value = (c.value as u8) & 0x7F;
                match c.controlNumber as u32 {
                    n if n == ControllerNumbers_::kPitchBend as u32 => Some(MidiEvent::PitchBend {
                        channel,
                        value: (((c.value2 as u16) & 0x7F) << 7) | value as u16,
                    }),
                    n if n == ControllerNumbers_::kAfterTouch as u32 => {
                        Some(MidiEvent::ChannelAftertouch {
                            channel,
                            pressure: value,
                        })
                    }
                    cc if cc < 128 => Some(MidiEvent::ControlChange {
                        channel,
                        controller: cc as u8,
                        value,
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

impl PluginImpl {
    /// Translate a MIDI controller through the prebuilt IMidiMapping table and queue the
    /// resulting processor automation (which also mirrors the value to the controller, so a
    /// plugin's editor follows CC-driven changes). Unmapped controllers are intentionally
    /// ignored: VST3 does not permit legacy controller-out events on the component's input
    /// event list.
    fn queue_mapped_midi_controller(
        &mut self,
        channel: MidiChannel,
        controller: u16,
        normalized: f64,
        sample_offset: i32,
    ) -> Result<()> {
        // Rebuild the table here if a restart invalidated it off-thread; a no-op on the audio
        // thread, which must never make controller calls.
        self.service_control_thread_caches();
        self.send_midi_controller_at(
            0,
            channel,
            crate::midi::MidiController::Midi1(controller),
            normalized,
            sample_offset,
        )?;
        Ok(())
    }

    #[allow(clippy::unnecessary_cast)]
    unsafe fn reapply_audio_bus_activation(&self) -> Result<()> {
        let reapply = |direction: i32, states: &[bool]| -> Result<()> {
            let count = self.component.getBusCount(kAudio as i32, direction).max(0) as usize;
            for (index, &active) in states.iter().take(count).enumerate() {
                if active {
                    let result =
                        self.component
                            .activateBus(kAudio as i32, direction, index as i32, 1);
                    if result != kResultOk {
                        return Err(Error::InterfaceError(format!(
                            "activateBus failed while re-applying audio bus \
                             ({direction}, {index}) after setBusArrangements: {result:#x}"
                        )));
                    }
                }
            }
            Ok(())
        };

        reapply(kInput as i32, &self.bus_activation.audio_inputs)?;
        reapply(kOutput as i32, &self.bus_activation.audio_outputs)?;
        Ok(())
    }

    /// Activate the buses a plugin should start with: every bus flagged `kDefaultActive`,
    /// plus the first `kMain` bus of each media type and direction even when unflagged.
    ///
    /// The main-bus rule exists because `kDefaultActive` is not universal. IK Multimedia's
    /// TR5 effects, for one, report their stereo main input and output with `flags == 0`;
    /// honouring the flag alone left both inactive, so `output_channel_count()` read 0 and
    /// the plugin was handed null channel pointers — an effect that silenced its track.
    /// Mainstream hosts always run the main buses, and plugins are written against that.
    /// Aux buses (sidechains, extra outputs) are still left to `Plugin::set_bus_active`.
    #[allow(clippy::unnecessary_cast)]
    unsafe fn activate_default_buses(component: &ComPtr<IComponent>) -> Result<BusActivationState> {
        let read_and_activate = |media: i32, direction: i32| -> Result<Vec<bool>> {
            let count = component.getBusCount(media, direction);
            let mut states = Vec::with_capacity(count.max(0) as usize);
            let mut main_seen = false;
            for index in 0..count {
                let mut info: BusInfo = std::mem::zeroed();
                let known = component.getBusInfo(media, direction, index, &mut info) == kResultOk;
                let mut active =
                    known && activates_at_load(info.busType, info.flags, &mut main_seen);
                if active {
                    let result = component.activateBus(media, direction, index, 1);
                    if result != kResultOk {
                        // The plugin asked for a flagged bus, so refusing it fails the load. A
                        // main bus activated only by the host's own rule stays inactive instead.
                        if info.flags & BusInfo_::BusFlags_::kDefaultActive as u32 != 0 {
                            return Err(Error::InterfaceError(format!(
                                "activateBus failed for default-active bus \
                                 ({media}, {direction}, {index}): {result:#x}"
                            )));
                        }
                        active = false;
                    }
                }
                states.push(active);
            }
            Ok(states)
        };

        Ok(BusActivationState {
            audio_inputs: read_and_activate(kAudio as i32, kInput as i32)?,
            audio_outputs: read_and_activate(kAudio as i32, kOutput as i32)?,
            event_inputs: read_and_activate(kEvent as i32, kInput as i32)?,
            event_outputs: read_and_activate(kEvent as i32, kOutput as i32)?,
        })
    }

    /// Get or create controller (handles both single-component and separate controller)
    unsafe fn get_or_create_controller(
        component: &ComPtr<IComponent>,
        factory: &ComPtr<IPluginFactory>,
        context: *mut FUnknown,
    ) -> Result<Option<ComPtr<IEditController>>> {
        // First, try to cast component to IEditController (single component)
        if let Some(controller) = component.cast::<IEditController>() {
            log::debug!("Component implements IEditController (single component)");
            return Ok(Some(controller));
        }

        // If not single component, try to get separate controller
        log::debug!("Component is separate from controller, getting controller class ID...");
        let mut controller_cid: [std::os::raw::c_char; 16] = [0; 16];
        let result = component.getControllerClassId(&mut controller_cid);

        if result != kResultOk {
            log::warn!("Failed to get controller class ID: {:#x}", result);
            return Ok(None);
        }

        log::debug!("Got controller class ID, creating controller...");
        let mut controller_ptr: *mut IEditController = ptr::null_mut();
        let create_result = factory.createInstance(
            controller_cid.as_ptr(),
            IEditController::IID.as_ptr() as *const std::os::raw::c_char,
            &mut controller_ptr as *mut _ as *mut _,
        );

        if create_result != kResultOk || controller_ptr.is_null() {
            log::warn!(
                "Failed to create controller: {:#x}, ptr is null: {}",
                create_result,
                controller_ptr.is_null()
            );
            return Ok(None);
        }

        let controller = ComPtr::<IEditController>::from_raw(controller_ptr)
            .ok_or_else(|| Error::InterfaceError("Failed to wrap controller".to_string()))?;

        // Initialize controller with the same host context as the component.
        log::debug!("Initializing controller...");
        let init_result = controller.initialize(context);
        if init_result != kResultOk {
            log::warn!("Failed to initialize controller: {:#x}", init_result);
            return Ok(None);
        }

        log::debug!("Controller created and initialized successfully");
        Ok(Some(controller))
    }

    /// Connect component and controller via IConnectionPoint
    unsafe fn connect_component_and_controller(
        component: &ComPtr<IComponent>,
        controller: &ComPtr<IEditController>,
        policy: crate::host::ConnectionPolicy,
    ) -> Result<Option<ConnectionPair>> {
        // Try to get connection points
        let comp_cp = component.cast::<IConnectionPoint>();
        let ctrl_cp = controller.cast::<IConnectionPoint>();

        if let (Some(comp_cp), Some(ctrl_cp)) = (comp_cp, ctrl_cp) {
            let connection = ConnectionPair::connect_with_policy(comp_cp, ctrl_cp, policy);
            if connection.is_some() {
                log::debug!("Components connected successfully ({policy:?})");
            } else {
                log::warn!("Component connection ({policy:?}) not established (continuing)");
            }
            Ok(connection)
        } else {
            log::debug!("Components do not support IConnectionPoint - might be single component");
            Ok(None) // Not an error - single components don't need connection
        }
    }
}

/// Push a value to the edit controller, tolerating the result codes real plugins return.
///
/// The SDK's reference `EditController` answers `kResultTrue` on success and `kResultFalse`
/// for an id it doesn't own, which makes the code look like a usable success signal — but
/// shipping plugins don't honour it. Dexed (JUCE) returns `kResultFalse` for parameter ids
/// 0/1/2 that it then applies correctly, so refusing to apply on a false would break
/// automation on real plugins. Log it and carry on; `log` skips the formatting entirely when
/// the level is disabled.
fn set_controller_parameter(controller: &ComPtr<IEditController>, id: u32, value: f64) {
    let result = unsafe { controller.setParamNormalized(id, value) };
    if result != kResultOk && result != kResultTrue {
        log::debug!(
            "setParamNormalized({id}) returned {result:#x}; applying anyway \
             (many plugins report kResultFalse on success)"
        );
    }
}

fn read_controller_parameters(controller: &ComPtr<IEditController>) -> Vec<Parameter> {
    let mut params = Vec::new();
    unsafe {
        let count = controller.getParameterCount();
        for i in 0..count {
            let mut info: ParameterInfo = std::mem::zeroed();
            if controller.getParameterInfo(i, &mut info) == kResultOk {
                params.push(Parameter {
                    id: info.id,
                    name: crate::internal::utils::vst_string_to_string(&info.title),
                    value: controller.getParamNormalized(info.id),
                    min: 0.0,
                    max: 1.0,
                    default: info.defaultNormalizedValue,
                    unit: crate::internal::utils::vst_string_to_string(&info.units),
                    step_count: info.stepCount,
                    can_automate: (info.flags & ParameterInfo_::ParameterFlags_::kCanAutomate) != 0,
                    is_read_only: (info.flags & ParameterInfo_::ParameterFlags_::kIsReadOnly) != 0,
                    is_bypass: (info.flags & ParameterInfo_::ParameterFlags_::kIsBypass) != 0,
                    is_list: (info.flags & ParameterInfo_::ParameterFlags_::kIsList) != 0,
                    flags: info.flags as u32,
                    unit_id: info.unitId,
                });
            }
        }
    }
    params
}

fn format_controller_parameter(
    controller: &ComPtr<IEditController>,
    id: u32,
    normalized: f64,
) -> Result<String> {
    if !normalized.is_finite() || !(0.0..=1.0).contains(&normalized) {
        return Err(Error::InvalidParameter(format!(
            "Value {normalized} is out of range [0.0, 1.0]"
        )));
    }
    unsafe {
        let mut buf: String128 = std::mem::zeroed();
        if controller.getParamStringByValue(id, normalized, &mut buf) == kResultOk {
            return Ok(crate::internal::utils::vst_string_to_string(&buf));
        }
    }
    Err(Error::InvalidParameter(format!(
        "Plugin could not format parameter {id}"
    )))
}

fn parse_controller_parameter(
    controller: &ComPtr<IEditController>,
    id: u32,
    text: &str,
) -> Result<f64> {
    if text.contains('\0') {
        return Err(Error::InvalidParameter(format!(
            "Parameter {id} text must not contain NUL characters"
        )));
    }
    let mut utf16: Vec<TChar> = text.encode_utf16().collect();
    if utf16.len() > MAX_PARSE_PARAMETER_UTF16 {
        return Err(Error::InvalidParameter(format!(
            "Parameter {id} text exceeds maximum length ({MAX_PARSE_PARAMETER_UTF16} UTF-16 code units)"
        )));
    }
    utf16.push(0);
    let mut value: ParamValue = f64::NAN;
    let result = unsafe { controller.getParamValueByString(id, utf16.as_mut_ptr(), &mut value) };
    if result != kResultOk && result != kResultTrue {
        return Err(Error::InvalidParameter(format!(
            "Plugin rejected text '{text}' for parameter {id}"
        )));
    }
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(Error::InvalidParameter(format!(
            "Plugin returned out-of-range value {value} when parsing '{text}' for parameter {id}"
        )));
    }
    Ok(value)
}

/// The part of a loaded plugin a control thread reaches through [`crate::plugin::ControlLink`]
/// while another thread holds the `Plugin`: the controller, the values the audio thread parked
/// for it, the dirty flag, and the host-request queue.
pub(crate) struct ControlShared {
    // `PluginImpl::drop` takes it out before the teardown, so a link that outlives the plugin
    // never calls a terminated controller, nor releases it after the module is unloaded. Only
    // control-thread calls and that drop take this lock; the audio thread never does.
    controller: Mutex<Option<ComPtr<IEditController>>>,
    deferred: Arc<ArrayQueue<(u32, f64, u64)>>,
    // Bounded lock-free latest-value mirror shared between DSP output, editor edits, preset
    // refresh, and control-thread controller delivery.
    param_mirror: Arc<ParameterMirror>,
    // Mirrored from `PluginImpl::is_processing` so ControlLink enforces combined-component state
    // capture safety without touching the Plugin lock.
    is_processing: Arc<AtomicBool>,
    // Set around `IAudioProcessor::process` on the DSP thread.
    in_process_call: Arc<AtomicBool>,
    // Shared with `HostApplication` so a control link can service foreground VST3 Data Exchange
    // queues on the UI thread without holding `Plugin` or `controller`.
    data_exchange: Arc<crate::internal::data_exchange::DataExchangeState>,
    dirty: Arc<AtomicBool>,
    // The handler's request queue (`IComponentHandler2`, `IUnitHandler`, `IProgress`, context
    // menus), behind its own lock, which the plugin takes to push and the audio thread never
    // takes.
    notifications: Arc<Mutex<Vec<crate::plugin::HostNotification>>>,
    // What a drain swaps into the queue, empty between drains and as large as the queue's cap,
    // so the plugin's next push into the queue it swapped in never reallocates.
    spare: Mutex<Vec<crate::plugin::HostNotification>>,
    // Raised by a drain that passed a request invalidating the unit cache, or a restart that
    // does; the `Plugin` takes it at its next control-thread entry, since only it holds the unit
    // cache.
    units_stale: AtomicBool,
    // Taken out with `controller`, and for the same reason: read for the event input bus count
    // a MIDI-mapping rebuild sizes its table by.
    component: Mutex<Option<ComPtr<IComponent>>>,
    // The handler's `restartComponent` word.
    restart: Arc<AtomicI32>,
    // The latency and IO restarts a link took from `restart`, which only the `Plugin` can apply,
    // through the processing lifecycle, at its next `service_host_requests`.
    lifecycle: AtomicI32,
    // `STALE_*` bits: the controller-derived tables out of date since the last rebuild was
    // taken. Atomic, so any thread marks it and a link takes it without the `Plugin`.
    stale: AtomicU8,
    // The last generation a rebuild or an in-call refresh was issued.
    generation: AtomicU64,
    control_thread: ThreadId,
    pub(crate) editor: EditorShared,
    // Read for a state save through a link: the plugin's class id, and whether its controller
    // is its component.
    class_uid: String,
    single_component: bool,
    // In-flight COM-call gate so `PluginImpl::drop` waits for every concurrent `ControlLink`
    // COM invocation (and its cloned `ComPtr` drop) to complete before running `terminate()`
    // and unloading the module.
    call_gate: ControlCallGate,
}

/// Coordinates concurrent `ControlLink` COM calls with `PluginImpl::drop`.
///
/// Any `ControlShared` method that invokes plugin COM code acquires a [`ControlCallGuard`] first
/// and drops all cloned `ComPtr`s before the guard drops. `PluginImpl::drop` calls
/// [`Self::begin_shutdown_and_drain`], which blocks new callers and waits until `in_flight == 0`
/// strictly before `terminate_component()` and module unload.
pub(crate) struct ControlCallGate {
    state: Mutex<ControlCallGateState>,
    drained: std::sync::Condvar,
}

struct ControlCallGateState {
    shutting_down: bool,
    in_flight: usize,
}

impl ControlCallGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(ControlCallGateState {
                shutting_down: false,
                in_flight: 0,
            }),
            drained: std::sync::Condvar::new(),
        }
    }

    fn enter(&self) -> Option<ControlCallGuard<'_>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.shutting_down {
            return None;
        }
        state.in_flight += 1;
        Some(ControlCallGuard { gate: self })
    }

    fn begin_shutdown(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.shutting_down = true;
    }

    fn wait_drained(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while state.in_flight > 0 {
            state = self
                .drained
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

struct ControlCallGuard<'a> {
    gate: &'a ControlCallGate,
}

impl Drop for ControlCallGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 && state.shutting_down {
            self.gate.drained.notify_all();
        }
    }
}

const EDITOR_CAP_UNSUPPORTED: u8 = 0;
const EDITOR_CAP_UNPROBED: u8 = 1;
const EDITOR_CAP_SUPPORTED: u8 = 2;

const fn encode_editor_capability(capability: EditorCapability) -> u8 {
    match capability {
        EditorCapability::Unsupported => EDITOR_CAP_UNSUPPORTED,
        EditorCapability::Unprobed => EDITOR_CAP_UNPROBED,
        EditorCapability::Supported => EDITOR_CAP_SUPPORTED,
    }
}

const fn decode_editor_capability(raw: u8) -> EditorCapability {
    match raw {
        EDITOR_CAP_SUPPORTED => EditorCapability::Supported,
        EDITOR_CAP_UNPROBED => EditorCapability::Unprobed,
        _ => EditorCapability::Unsupported,
    }
}

/// The plugin's editor view and what it is built with, behind a lock the audio thread never
/// takes, so the `Plugin` and a [`crate::plugin::ControlLink`] open and close it alike and
/// neither holds the `Plugin` across the view's calls.
pub(crate) struct EditorShared {
    view: Mutex<EditorView>,
    // The IPlugFrame handed to the view, and the slot it writes requested sizes into.
    plug_frame: ComWrapper<HostPlugFrame>,
    editor_resize: Arc<Mutex<Option<(i32, i32)>>>,
    #[cfg(target_os = "linux")]
    run_loop: Arc<Mutex<RunLoopRegistry>>,
    probe_policy: EditorProbePolicy,
    capability: AtomicU8,
}

struct EditorView {
    view: Option<ComPtr<IPlugView>>,
    scale: f32,
}

impl EditorShared {
    /// An editor with no view and a frame of its own, for a test's `ControlShared`.
    #[cfg(test)]
    fn unattached() -> Self {
        Self::unattached_with_policy(
            EditorProbePolicy::ProbeOnLoad,
            EditorCapability::Unsupported,
        )
    }

    #[cfg(test)]
    fn unattached_with_policy(
        probe_policy: EditorProbePolicy,
        capability: EditorCapability,
    ) -> Self {
        let editor_resize = Arc::new(Mutex::new(None));
        #[cfg(target_os = "linux")]
        let run_loop = Arc::new(Mutex::new(RunLoopRegistry::new()));
        Self {
            view: Mutex::new(EditorView {
                view: None,
                scale: 1.0,
            }),
            #[cfg(target_os = "linux")]
            plug_frame: create_host_plug_frame(editor_resize.clone(), run_loop.clone()),
            #[cfg(not(target_os = "linux"))]
            plug_frame: create_host_plug_frame(editor_resize.clone()),
            editor_resize,
            #[cfg(target_os = "linux")]
            run_loop,
            probe_policy,
            capability: AtomicU8::new(encode_editor_capability(capability)),
        }
    }

    pub(crate) fn capability(&self) -> EditorCapability {
        decode_editor_capability(self.capability.load(Ordering::Acquire))
    }

    pub(crate) fn set_capability(&self, capability: EditorCapability) {
        self.capability
            .store(encode_editor_capability(capability), Ordering::Release);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EditorView> {
        self.view
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn is_open(&self) -> bool {
        self.lock().view.is_some()
    }

    /// `call` on the open view, or `None` when no editor is open.
    pub(crate) fn with_view<T>(&self, call: impl FnOnce(&ComPtr<IPlugView>) -> T) -> Option<T> {
        self.lock().view.as_ref().map(call)
    }

    pub(crate) fn take_resize_request(&self) -> Option<(i32, i32)> {
        self.editor_resize.lock().ok().and_then(|mut s| s.take())
    }
}

impl ControlShared {
    fn enter_com_call(&self) -> Option<ControlCallGuard<'_>> {
        self.call_gate.enter()
    }

    /// Block new `ControlLink` COM calls, clear shared `controller`/`component` handles, and wait
    /// until every in-flight `ControlLink` COM call (and its cloned `ComPtr` drop) has finished.
    fn begin_shutdown_and_drain(&self) {
        self.call_gate.begin_shutdown();
        *self
            .controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        *self
            .component
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
        self.call_gate.wait_drained();
    }

    /// Build the editor's view and attach it to `parent`, holding only the editor's lock.
    pub(crate) fn open_editor(&self, parent: *mut std::ffi::c_void) -> Result<()> {
        self.open_editor_fitting(parent, |_| {})
    }

    /// [`Self::open_editor`], calling `fit` with the size the view reports just before it is
    /// attached, so the host can size `parent` to it first: JUCE 6.0 and older place their view
    /// from the parent's height at attach time, and land offset when the parent is resized
    /// after. Not called when the view cannot report a usable size before it is attached.
    pub(crate) fn open_editor_fitting(
        &self,
        parent: *mut std::ffi::c_void,
        fit: impl FnOnce((i32, i32)),
    ) -> Result<()> {
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::Other("the plugin is gone".to_string()));
        };
        let mut editor = self.editor.lock();
        if editor.view.is_some() {
            return Err(Error::Other("Editor already open".to_string()));
        }
        if parent.is_null() {
            return Err(Error::Other(
                "editor parent window handle is null".to_string(),
            ));
        }

        // A clone, so the controller's lock is not held across the plugin's view calls.
        let controller = self
            .controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if let Some(ref controller) = controller {
            unsafe {
                // Create editor view
                let view_type = c"editor".as_ptr();
                let view_ptr = controller.createView(view_type);
                if view_ptr.is_null() {
                    self.editor.set_capability(EditorCapability::Unsupported);
                    return Err(Error::Other(
                        "cannot open editor: plugin controller returned no editor view \
                         (createView returned null)"
                            .to_string(),
                    ));
                }

                let view = ComPtr::<IPlugView>::from_raw(view_ptr)
                    .ok_or_else(|| Error::Other("Failed to wrap view".to_string()))?;

                // Ask the view for its size, for `fit`, unless lazy/no-probe mode requires
                // sizing strictly from the attached view. This is never a gate: views that
                // build their UI in `attached()` fail or return an empty rect before attach and
                // report their real size once attached.
                let reported = if self.editor.probe_policy == EditorProbePolicy::Lazy {
                    None
                } else {
                    let mut view_rect = ViewRect {
                        left: 0,
                        top: 0,
                        right: 400,
                        bottom: 300,
                    };

                    let size_result = view.getSize(&mut view_rect);
                    if size_result != kResultOk {
                        log::debug!(
                            "IPlugView::getSize failed before attach ({size_result:#x}); opening \
                             anyway and waiting for the view to report its size"
                        );
                        None
                    } else {
                        view_rect_size(&view_rect)
                            .inspect_err(|error| {
                                log::debug!(
                                    "IPlugView::getSize returned an unusable rect before attach: \
                                     {error}"
                                )
                            })
                            .ok()
                    }
                };

                // Hand the plugin an IPlugFrame (before attach, per the SDK) so it can
                // request host-side resizes; requests land in `editor_resize`.
                //
                // A view is allowed to decline: `setFrame` is optional, and one that answers
                // `kNotImplemented` (IK Multimedia's Philharmonik 2) simply never asks the
                // host to resize it. Losing resize requests is a much smaller loss than
                // losing the editor, so this is reported and not raised.
                let frame = self
                    .editor
                    .plug_frame
                    .to_com_ptr::<IPlugFrame>()
                    .ok_or_else(|| {
                        Error::Other("Failed to create editor plug frame".to_string())
                    })?;
                let frame_result = view.setFrame(frame.as_ptr());
                if frame_result != kResultOk && frame_result != kResultTrue {
                    log::debug!(
                        "plugin declined the editor plug frame ({frame_result:#x}); \
                         host-side resize requests will not arrive"
                    );
                }

                // Offer the current scale factor, but never let the answer decide whether the
                // editor opens: a view that declines simply renders at its own scale.
                let _ = set_view_scale_factor(&view, editor.scale);

                // Platform-specific attachment
                #[cfg(target_os = "macos")]
                let platform_type = kPlatformTypeNSView;
                #[cfg(target_os = "windows")]
                let platform_type = kPlatformTypeHWND;
                #[cfg(target_os = "linux")]
                let platform_type = kPlatformTypeX11EmbedWindowID;
                #[cfg(target_os = "android")]
                {
                    let _ = (fit, reported);
                    view.setFrame(std::ptr::null_mut());
                    return Err(Error::Other(
                        "embedded VST3 editors are not supported on Android".to_string(),
                    ));
                }

                // Check platform support
                #[cfg(not(target_os = "android"))]
                if view.isPlatformTypeSupported(platform_type) != kResultOk {
                    view.setFrame(std::ptr::null_mut());
                    return Err(Error::Other("Platform type not supported".to_string()));
                }

                #[cfg(not(target_os = "android"))]
                if let Some(size) = reported {
                    fit(size);
                }

                // Attach to parent window
                #[cfg(not(target_os = "android"))]
                let attach_result = view.attached(parent, platform_type);
                #[cfg(not(target_os = "android"))]
                if attach_result != kResultOk {
                    view.setFrame(std::ptr::null_mut());
                    return Err(Error::Other(format!(
                        "Failed to attach view: {:#x}",
                        attach_result
                    )));
                }

                #[cfg(not(target_os = "android"))]
                {
                    editor.view = Some(view);
                    self.editor.set_capability(EditorCapability::Supported);
                    Ok(())
                }
            }
        } else {
            self.editor.set_capability(EditorCapability::Unsupported);
            Err(Error::Other(
                "cannot open editor: plugin exposes no edit controller".to_string(),
            ))
        }
    }

    /// Detach and release the editor's view, holding only the editor's lock.
    pub(crate) fn close_editor(&self) -> Result<()> {
        let mut editor = self.editor.lock();
        let mut close_error = None;
        if let Some(view) = editor.view.take() {
            unsafe {
                let removed_result = view.removed();
                // Break the view -> host-frame reference before releasing the view. The frame
                // intentionally never retains the view, so this also avoids a COM retain cycle.
                let frame_result = view.setFrame(std::ptr::null_mut());
                if removed_result != kResultOk && removed_result != kResultTrue {
                    close_error = Some(Error::Other(format!(
                        "Failed to detach editor view: {removed_result:#x}"
                    )));
                } else if frame_result != kResultOk && frame_result != kResultTrue {
                    // Same reasoning as `open_editor`: a view that never accepted a frame
                    // cannot clear one, and a plugin that opened must be able to close.
                    log::debug!(
                        "plugin declined clearing the editor plug frame: {frame_result:#x}"
                    );
                }
            }
        }
        // Drop any run-loop registrations the editor left behind through `HostPlugFrame`.
        // A well-behaved plugin unregisters its own handlers and timers during `removed()`,
        // but one that doesn't would otherwise leave live ComPtrs into a view that no longer
        // exists — and since `Plugin::service_run_loop` and `ControlLink::service_run_loop`
        // are public with no editor-open guard, a host driving either from its frame loop
        // would then dispatch straight into the removed view.
        //
        // Registrations made through `HostApplication` (`RunLoopOwner::HostContext`) belong
        // to the plugin instance rather than the editor view and are preserved until unload.
        #[cfg(target_os = "linux")]
        clear_run_loop_owner(&self.editor.run_loop, RunLoopOwner::PlugFrame);
        close_error.map_or(Ok(()), Err)
    }

    pub(crate) fn is_single_component(&self) -> bool {
        self.single_component
    }

    pub(crate) fn is_processing(&self) -> bool {
        self.is_processing.load(Ordering::Acquire)
    }

    pub(crate) fn restore_revision(&self) -> u64 {
        self.param_mirror.restore_revision()
    }

    fn ensure_control_thread(&self, op: &str) -> Result<()> {
        if thread::current().id() != self.control_thread {
            return Err(Error::Other(format!(
                "{op} must be called on the plugin control thread"
            )));
        }
        Ok(())
    }

    fn clone_controller(&self) -> Result<ComPtr<IEditController>> {
        self.controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .ok_or_else(|| Error::InterfaceError("No controller available".to_string()))
    }

    pub(crate) fn get_parameter(&self, id: u32) -> Result<f64> {
        self.ensure_control_thread("ControlLink::get_parameter")?;
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::InterfaceError("No controller available".to_string()));
        };
        let controller = self.clone_controller()?;
        Ok(unsafe { controller.getParamNormalized(id) })
    }

    pub(crate) fn get_parameters(&self) -> Result<Vec<Parameter>> {
        self.ensure_control_thread("ControlLink::get_parameters")?;
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::InterfaceError("No controller available".to_string()));
        };
        let controller = self.clone_controller()?;
        Ok(read_controller_parameters(&controller))
    }

    pub(crate) fn format_parameter(&self, id: u32, normalized: f64) -> Result<String> {
        self.ensure_control_thread("ControlLink::format_parameter")?;
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::InterfaceError("No controller available".to_string()));
        };
        let controller = self.clone_controller()?;
        format_controller_parameter(&controller, id, normalized)
    }

    pub(crate) fn parse_parameter(&self, id: u32, text: &str) -> Result<f64> {
        self.ensure_control_thread("ControlLink::parse_parameter")?;
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::InterfaceError("No controller available".to_string()));
        };
        let controller = self.clone_controller()?;
        parse_controller_parameter(&controller, id, text)
    }

    /// Capture explicit component and controller state streams without locking `Plugin`.
    ///
    /// For combined single-component plugins (`single_component == true`), refuses to enter
    /// `IComponent::getState` while audio processing is active so audio processing cannot be
    /// entered unsafely.
    pub(crate) fn capture_state(&self) -> Result<PluginStateSnapshot> {
        self.ensure_control_thread("ControlLink::capture_state")?;
        if self.single_component
            && (self.is_processing.load(Ordering::Acquire)
                || self.in_process_call.load(Ordering::Acquire))
        {
            return Err(Error::Other(
                "cannot capture state via ControlLink on a combined single-component plugin \
                 while processing; stop processing first or use Plugin::save_state"
                    .to_string(),
            ));
        }
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::Other("the plugin is gone".to_string()));
        };
        let component = self
            .component
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .ok_or_else(|| Error::Other("the plugin is gone".to_string()))?;
        let controller = self
            .controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .filter(|_| !self.single_component);
        let (component, controller) = unsafe { read_state(&component, controller.as_ref())? };
        Ok(PluginStateSnapshot {
            class_uid: self.class_uid.clone(),
            single_component: self.single_component,
            component,
            controller,
        })
    }

    /// Capture only `IEditController::getState` without touching `IComponent`.
    ///
    /// Returns `Ok(None)` for combined single-component plugins (no separate controller stream)
    /// and for split controllers that decline `getState`.
    pub(crate) fn capture_controller_state(&self) -> Result<Option<Vec<u8>>> {
        self.ensure_control_thread("ControlLink::capture_controller_state")?;
        if self.single_component {
            return Ok(None);
        }
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Ok(None);
        };
        let controller = self
            .controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let Some(controller) = controller else {
            return Ok(None);
        };
        unsafe {
            let stream = create_memory_stream_with_metadata(None, StreamStateType::Project);
            let stream_ptr = stream.to_com_ptr::<IBStream>().ok_or_else(|| {
                Error::InterfaceError("Failed to create controller state stream".into())
            })?;
            let result = controller.getState(stream_ptr.as_ptr());
            if result == kResultOk {
                Ok(Some(stream.take_vec()))
            } else if result == kNotImplemented || result == kResultFalse {
                Ok(None)
            } else {
                Err(Error::Other(format!(
                    "Failed to save controller state (getState: {result:#x})"
                )))
            }
        }
    }

    pub(crate) fn drain_output_parameter_changes(&self) -> Vec<(u32, f64)> {
        self.param_mirror.drain_processor_output_for_observer()
    }

    pub(crate) fn drain_parameter_mirror(
        &self,
        source: ParameterFeedbackSource,
    ) -> Vec<ParameterMirrorEntry> {
        self.param_mirror.drain_source(source)
    }

    pub(crate) fn latest_parameter_value(&self, id: u32) -> Option<ParameterMirrorEntry> {
        self.param_mirror.latest(id)
    }

    pub(crate) fn latest_parameter_value_for(
        &self,
        source: ParameterFeedbackSource,
        id: u32,
    ) -> Option<ParameterMirrorEntry> {
        self.param_mirror.latest_for(source, id)
    }

    pub(crate) fn parameter_mirror_stats(&self) -> ParameterMirrorStats {
        self.param_mirror.stats()
    }

    pub(crate) fn refresh_parameter_mirror(&self) -> Result<usize> {
        self.ensure_control_thread("ControlLink::refresh_parameter_mirror")?;
        self.service();
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::InterfaceError("No controller available".to_string()));
        };
        let controller = self.clone_controller()?;
        let (refresh_rev, refresh_gen) = self.param_mirror.begin_refresh();
        let mut recorded = 0;
        unsafe {
            let count = controller.getParameterCount();
            for i in 0..count {
                let mut info: ParameterInfo = std::mem::zeroed();
                if controller.getParameterInfo(i, &mut info) == kResultOk {
                    let value = controller.getParamNormalized(info.id);
                    if value.is_finite()
                        && self.param_mirror.record_preset_refresh(
                            info.id,
                            value,
                            refresh_rev,
                            refresh_gen,
                        )
                    {
                        recorded += 1;
                    }
                }
            }
        }
        Ok(recorded)
    }

    /// Fire the editor's due run-loop timers and notify its ready file descriptors, as
    /// `PluginImpl::service_run_loop` does, from the same registry. Nothing off Linux, where the
    /// host keeps no run loop for the editor.
    pub(crate) fn service_run_loop(&self) {
        #[cfg(target_os = "linux")]
        if let Some(_call_guard) = self.enter_com_call() {
            service_editor_run_loop(&self.editor.run_loop);
        }
    }

    /// The open view's size, or `None` when no editor is open.
    pub(crate) fn open_editor_size(&self) -> Option<Result<(i32, i32)>> {
        let _call_guard = self.enter_com_call()?;
        self.editor.with_view(|view| unsafe {
            let mut view_rect = ViewRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if view.getSize(&mut view_rect) != kResultOk {
                return Err(Error::Other("Failed to query open editor size".to_string()));
            }
            view_rect_size(&view_rect)
        })
    }

    /// Offer the open view `factor`, and keep it for the next open.
    pub(crate) fn set_editor_scale_factor(&self, factor: f32) -> Result<bool> {
        if !factor.is_finite() || factor <= 0.0 {
            return Err(Error::Other(
                "editor scale factor must be finite and greater than zero".to_string(),
            ));
        }
        let Some(_call_guard) = self.enter_com_call() else {
            return Err(Error::Other("the plugin is gone".to_string()));
        };
        let mut editor = self.editor.lock();
        let supported = match editor.view.as_ref() {
            Some(view) => unsafe { set_view_scale_factor(view, factor)? },
            None => false,
        };
        editor.scale = factor;
        Ok(supported)
    }

    /// Observed editor availability without creating a speculative view.
    pub(crate) fn editor_capability(&self) -> EditorCapability {
        if self.editor.is_open() {
            EditorCapability::Supported
        } else {
            self.editor.capability()
        }
    }

    /// Whether the plugin has a confirmed editor: its confirmed load-time/open state, an open
    /// view, or — under `EditorProbePolicy::ProbeOnLoad` — a probe view built and released.
    /// Under `EditorProbePolicy::Lazy`, never calls `createView`.
    pub(crate) fn has_editor(&self) -> bool {
        if self.editor.capability() == EditorCapability::Supported || self.editor.is_open() {
            return true;
        }
        if self.editor.probe_policy == EditorProbePolicy::Lazy {
            return false;
        }
        let Some(_call_guard) = self.enter_com_call() else {
            return false;
        };
        let controller = self
            .controller
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let Some(controller) = controller else {
            return false;
        };
        // Released unattached, so never `removed()`, as `PluginImpl::has_editor`'s probe.
        let supported = unsafe {
            ComPtr::<IPlugView>::from_raw(controller.createView(c"editor".as_ptr())).is_some()
        };
        if supported {
            self.editor.set_capability(EditorCapability::Supported);
        }
        supported
    }

    /// Apply the parked audio-thread values and staged processor `outputParameterChanges`
    /// feedback to the controller, returning how many were delivered, then pump bounded
    /// foreground VST3 Data Exchange blocks without holding the controller lock. Nothing off
    /// the control thread, where an `IEditController` call does not belong, or once the plugin
    /// is gone.
    pub(crate) fn service(&self) -> usize {
        if thread::current().id() != self.control_thread {
            return 0;
        }
        let Some(_call_guard) = self.enter_com_call() else {
            return 0;
        };
        // Clone the controller handle and immediately drop the lock before invoking any COM
        // callback so neither audio locks nor the controller mutex are held during delivery.
        let controller = {
            let guard = self
                .controller
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            guard.clone()
        };
        let Some(controller) = controller else {
            return 0;
        };
        let current_rev = self.restore_revision();
        let mut applied = 0;
        while let Some((id, value, rev)) = self.deferred.pop() {
            if rev < current_rev {
                self.param_mirror.count_stale_discard();
                continue;
            }
            set_controller_parameter(&controller, id, value);
            applied += 1;
        }
        self.param_mirror
            .drain_processor_output_for_controller(current_rev, |id, value| {
                set_controller_parameter(&controller, id, value);
                applied += 1;
            });
        let _ = self.data_exchange.service_foreground();
        applied
    }

    /// Whether `setDirty(true)` was called since the last take; clears it.
    pub(crate) fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Drain the handler's requests on any thread, and mark the unit cache stale when one of
    /// them invalidates it. Takes neither the `Plugin` nor a lock the audio thread takes, and
    /// holds the one a plugin pushes under only to swap the queue for the spare.
    pub(crate) fn take_host_notifications(&self) -> Vec<crate::plugin::HostNotification> {
        self.take_host_notifications_probed(|| {})
    }

    // `collecting` runs after the swap, just before the queue is collected: a test seam.
    fn take_host_notifications_probed(
        &self,
        collecting: impl FnOnce(),
    ) -> Vec<crate::plugin::HostNotification> {
        // Only drains take the spare's lock, so a plugin never waits on it.
        let mut spare = self
            .spare
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::swap(
            &mut *self
                .notifications
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
            &mut *spare,
        );
        collecting();
        #[allow(clippy::drain_collect)]
        let taken: Vec<_> = spare.drain(..).collect();
        if taken
            .iter()
            .any(crate::plugin::HostNotification::invalidates_unit_cache)
        {
            self.units_stale.store(true, Ordering::Release);
            // Marked stale rather than cleared: an emptied table silently turns every MIDI
            // ProgramChange into a no-op until something rebuilds it, whereas a stale table still
            // routes to the previous parameter.
            self.mark_stale(DirtyCaches::PROGRAM_CHANGE);
        }
        taken
    }

    /// Take the plugin's `restartComponent` flags and mark the tables, and the unit cache, they
    /// leave stale, on any thread: atomic swaps and ors, so it neither waits nor allocates.
    pub(crate) fn take_restart_flags(&self) -> crate::plugin::RestartFlags {
        let flags = crate::plugin::RestartFlags::from_bits(self.restart.swap(0, Ordering::AcqRel));
        self.mark_stale(DirtyCaches::from_restart(flags));
        if flags.bits() & (RestartFlags_::kParamTitlesChanged | RestartFlags_::kReloadComponent)
            != 0
        {
            self.units_stale.store(true, Ordering::Release);
        }
        flags
    }

    /// [`Self::take_restart_flags`] for a control link, which also keeps the latency and IO
    /// restarts among the flags for the `Plugin`'s next `service_host_requests` to apply.
    pub(crate) fn take_link_restart_flags(&self) -> crate::plugin::RestartFlags {
        let flags = self.take_restart_flags();
        let lifecycle = flags.bits() & (RestartFlags_::kLatencyChanged | RestartFlags_::kIoChanged);
        if lifecycle != 0 {
            self.lifecycle.fetch_or(lifecycle, Ordering::AcqRel);
        }
        flags
    }

    /// Take the latency and IO restarts a link took since the last take, clearing them.
    fn take_lifecycle_restarts(&self) -> i32 {
        self.lifecycle.swap(0, Ordering::AcqRel)
    }

    /// Mark `stale` out of date, on any thread, until a rebuild is taken.
    fn mark_stale(&self, stale: DirtyCaches) {
        let bits = stale.bits();
        if bits != 0 {
            self.stale.fetch_or(bits, Ordering::AcqRel);
        }
    }

    /// Take the stale marks, clearing them.
    fn take_stale(&self) -> DirtyCaches {
        DirtyCaches::from_bits(self.stale.swap(0, Ordering::AcqRel))
    }

    /// A generation newer than any issued before.
    fn issue_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Take the tables marked stale for a rebuild, without the `Plugin`: `None` when none is,
    /// off the control thread, or once the plugin is gone. The marks are cleared before the
    /// generation is issued, so a mark set after this take survives it and the next take, newer,
    /// rebuilds over what this one builds. Takes the component's lock, which the audio thread
    /// never takes, to read the event input bus count.
    pub(crate) fn take_cache_rebuild(self: &Arc<Self>) -> Option<CacheRebuild> {
        if thread::current().id() != self.control_thread {
            return None;
        }
        let component = self
            .component
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let component = component.as_ref()?;
        self.take_rebuild_sized(|| unsafe {
            midi_mapping_bus_count(component.getBusCount(kEvent as i32, kInput as i32))
        })
    }

    /// The body of [`Self::take_cache_rebuild`], with the bus count read by `buses` only when
    /// the MIDI map is stale.
    fn take_rebuild_sized(self: &Arc<Self>, buses: impl FnOnce() -> usize) -> Option<CacheRebuild> {
        let stale = self.take_stale();
        if !stale.midi_mapping && !stale.program_change {
            return None;
        }
        Some(CacheRebuild {
            marks: RebuildMarks {
                shared: Arc::clone(self),
                wanted: stale,
                installed: false,
            },
            generation: self.issue_generation(),
            midi_buses: stale.midi_mapping.then(buses),
        })
    }

    /// Whether a drain left the unit cache stale since the `Plugin` last took the mark.
    #[cfg(test)]
    pub(crate) fn units_stale(&self) -> bool {
        self.units_stale.load(Ordering::Acquire)
    }

    /// Take the mark a drain or a restart left on the unit cache, clearing it.
    pub(crate) fn take_units_stale(&self) -> bool {
        self.units_stale.swap(false, Ordering::AcqRel)
    }
}

/// Decide whether a polled Linux `IRunLoop` file descriptor should invoke
/// `IEventHandler::onFDIsSet`.
///
/// - `POLLNVAL` (closed/invalid descriptor) is never dispatched, even for X11
///   connections, preserving descriptor lifetime across editor close/reopen.
/// - Any descriptor reporting `POLLIN | POLLERR | POLLHUP` is dispatched.
/// - An X11 server connection with `revents == 0` (open socket, no kernel-queued
///   bytes) is still dispatched once per tick so VSTGUI/XCB clients can drain
///   events already buffered in userspace during synchronous X11 round trips.
/// - Non-X11 descriptors with `revents == 0` are never dispatched, preventing
///   UI-thread CPU spin or blocking reads.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn should_dispatch_run_loop_fd(kind: RunLoopFdKind, revents: i16) -> bool {
    const READY_MASK: i16 = {
        #[cfg(target_os = "linux")]
        {
            libc::POLLIN | libc::POLLERR | libc::POLLHUP
        }
        #[cfg(not(target_os = "linux"))]
        {
            0x0001 | 0x0008 | 0x0010
        }
    };
    const NVAL_MASK: i16 = {
        #[cfg(target_os = "linux")]
        {
            libc::POLLNVAL
        }
        #[cfg(not(target_os = "linux"))]
        {
            0x0020
        }
    };
    if revents & NVAL_MASK != 0 {
        return false;
    }
    if revents & READY_MASK != 0 {
        return true;
    }
    matches!(kind, RunLoopFdKind::X11Connection)
}

/// Fire due `IRunLoop` timers and notify registered file descriptors from the
/// shared registry backing `HostApplication` and `HostPlugFrame`.
///
/// Per-tick work is bounded (`MAX_RUN_LOOP_TIMERS_PER_TICK` timers and
/// `MAX_RUN_LOOP_HANDLERS_PER_TICK` descriptor notifications, each entry at most
/// once per tick, round-robin when capped). Every callback runs with the registry
/// lock released and re-checks liveness before invoking, so re-entrant
/// `register*`/`unregister*` or editor close cannot deadlock or dispatch into a
/// removed handler.
#[cfg(target_os = "linux")]
fn service_editor_run_loop(run_loop: &Mutex<RunLoopRegistry>) {
    use vst3::Steinberg::Linux::{IEventHandlerTrait, ITimerHandlerTrait};

    // 1. Fire due timers (bounded per tick, round-robin on cap).
    let now = std::time::Instant::now();
    let mut due = Vec::new();
    {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        if reg.is_closed() {
            return;
        }
        let len = reg.timers.len();
        if len > 0 {
            let start = reg.timer_cursor % len;
            let mut capped_next = None;
            for offset in 0..len {
                let idx = (start + offset) % len;
                let timer = &mut reg.timers[idx];
                if now >= timer.due {
                    timer.due = now + std::time::Duration::from_millis(timer.interval_ms);
                    due.push((timer.id, timer.handler.clone()));
                    if due.len() >= MAX_RUN_LOOP_TIMERS_PER_TICK {
                        capped_next = Some((idx + 1) % len);
                        break;
                    }
                }
            }
            reg.timer_cursor = capped_next.unwrap_or(0);
        }
    }
    for (id, handler) in due {
        let still_live = {
            let reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
            !reg.is_closed() && reg.has_timer(id)
        };
        if still_live {
            unsafe { handler.onTimer() };
        }
    }

    // 2. Poll registered fds (zero timeout - never blocks the UI thread) and
    // notify ready descriptors plus valid X11 connections (at most once per tick).
    let (handlers, start_cursor) = {
        let reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        if reg.is_closed() || reg.handlers.is_empty() {
            return;
        }
        let start = reg.handler_cursor % reg.handlers.len();
        let snapshot: Vec<_> = reg
            .handlers
            .iter()
            .map(|entry| (entry.id, entry.handler.clone(), entry.fd, entry.kind))
            .collect();
        (snapshot, start)
    };

    let mut fds: Vec<libc::pollfd> = handlers
        .iter()
        .map(|&(_, _, fd, _)| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let mut ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
    if ready < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
        for pfd in &mut fds {
            pfd.revents = 0;
        }
        ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
    }
    if ready < 0 {
        return;
    }

    let len = handlers.len();
    let mut dispatched = 0usize;
    let mut next_cursor = 0usize;
    for offset in 0..len {
        let idx = (start_cursor + offset) % len;
        let pfd = &fds[idx];
        let (id, ref handler, fd, kind) = handlers[idx];
        if !should_dispatch_run_loop_fd(kind, pfd.revents) {
            continue;
        }
        let still_live = {
            let reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
            !reg.is_closed() && reg.has_handler(id)
        };
        if !still_live {
            continue;
        }
        unsafe { handler.onFDIsSet(fd) };
        dispatched += 1;
        if dispatched >= MAX_RUN_LOOP_HANDLERS_PER_TICK {
            next_cursor = (idx + 1) % len;
            break;
        }
    }
    {
        let mut reg = run_loop.lock().unwrap_or_else(|poison| poison.into_inner());
        reg.handler_cursor = next_cursor;
    }
    drop(handlers);
}

/// The cached units, or `None` when none are cached or a control link's drain or restart marked
/// them stale since. The mark is taken, as `adopt_stale_units` takes it, so one mark costs one
/// query of the plugin; whatever set it marked the program-change table stale itself.
fn fresh_cached_units(
    control: &ControlShared,
    cache: &Mutex<Option<Vec<crate::plugin::PluginUnit>>>,
) -> Option<Vec<crate::plugin::PluginUnit>> {
    let mut cache = cache.lock().unwrap_or_else(|poison| poison.into_inner());
    if control.take_units_stale() {
        *cache = None;
    }
    cache.clone()
}

/// Map a sample offset within the caller's block onto one chunk of it.
///
/// Returns the offset rebased to the chunk (`0..frames`), or `None` when the offset belongs to
/// a different chunk. Anything scheduled past the end of the caller's block lands at the end of
/// the final chunk rather than being dropped — a note scheduled near `block_size` still sounds
/// when the device hands over a shorter block.
fn chunk_offset(
    sample_offset: i32,
    chunk_start: usize,
    frames: usize,
    is_last: bool,
) -> Option<i32> {
    let start = chunk_start as i64;
    let end = start + frames as i64;
    // A negative offset is undefined in VST3; treat it as the start of the block.
    let offset = i64::from(sample_offset.max(0));
    if offset < start {
        None
    } else if offset < end {
        Some((offset - start) as i32)
    } else if is_last {
        Some(frames.saturating_sub(1) as i32)
    } else {
        None
    }
}

/// Where the audio thread puts the editor's gestures as `process` hears them
/// (`Plugin::capture_parameter_edits`): the buffer, and the chunk's frame in the caller's block.
struct HeardEdits<'a> {
    handler: &'a ComponentHandler,
    heard: &'a mut Vec<(i32, crate::plugin::ParameterEdit)>,
    offset: i32,
}

impl HeardEdits<'_> {
    /// Move the whole gesture log into the buffer at this chunk's frame. Called only while the
    /// value list is held and its values delivered, so `performEdit`, which pushes a value
    /// before its gesture and never holds both locks, cannot have a gesture here whose value
    /// is still to come: each one is heard in this chunk or was heard earlier, never later. A
    /// held log is left for the next chunk, which stamps its gestures late, never early. A
    /// gesture past the buffer's reserve is dropped and counted; nothing allocates or frees.
    fn take(self) {
        let mut log = match self.handler.edit_log().try_lock() {
            Ok(log) => log,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        for edit in log.drain(..) {
            if self.heard.len() < self.heard.capacity() {
                self.heard.push((self.offset, edit));
            } else {
                self.handler.count_edit_refusal();
            }
        }
    }
}

/// Move the edits the plugin's editor made with `performEdit` into the processor's input
/// queue at offset 0, and into the stash the host's display poll drains; then, when `heard`
/// is given, the gesture log into it (see [`HeardEdits::take`]).
///
/// Runs on the audio thread, so it never waits: `performEdit` takes `edits` on the editor's
/// thread and the host's poll takes `stash` on its own, and either may hold its lock when a
/// block starts. A lock that is held leaves the edits where they are for the next block,
/// which loses none of them and delays them by one block. A poisoned `edits` is skipped and a
/// poisoned `stash` gets no copy, as with a blocking lock. Returns whether the edits were
/// drained.
fn drain_editor_edits(
    edits: &Mutex<Vec<(u32, f64)>>,
    input: &ParameterChanges,
    stash: &Mutex<Vec<(u32, f64)>>,
    heard: Option<HeardEdits<'_>>,
) -> bool {
    let Ok(mut gui_changes) = edits.try_lock() else {
        return false;
    };
    let delivered = deliver_editor_edits(&mut gui_changes, input, stash);
    if let Some(heard) = heard.filter(|_| delivered) {
        heard.take();
    }
    delivered
}

/// The body of [`drain_editor_edits`], with the value list held.
fn deliver_editor_edits(
    gui_changes: &mut Vec<(u32, f64)>,
    input: &ParameterChanges,
    stash: &Mutex<Vec<(u32, f64)>>,
) -> bool {
    if gui_changes.is_empty() {
        return true;
    }
    // Taken before any edit is enqueued, so a busy stash cannot leave an edit delivered to
    // the processor and still pending for the next block.
    let mut stash = match stash.try_lock() {
        Ok(stash) => Some(stash),
        Err(TryLockError::Poisoned(_)) => None,
        Err(TryLockError::WouldBlock) => return false,
    };
    for &(id, value) in gui_changes.iter() {
        input.enqueue(id, 0, value);
    }
    let Some(stash) = stash.as_mut() else {
        gui_changes.clear();
        return true;
    };
    // Bounded: nothing drains the stash unless the host polls `get_parameter_changes`, and
    // the realtime runner never does, so an unbounded append here would grow forever and
    // reallocate on the audio thread. Both buffers are pre-reserved to the cap, so the
    // steady-state append allocates nothing.
    let room = MAX_EDITOR_FEEDBACK.saturating_sub(stash.len());
    if room >= gui_changes.len() {
        stash.append(gui_changes);
    } else {
        stash.extend(gui_changes.drain(..room));
        gui_changes.clear();
    }
    true
}

/// Stage the events belonging to one chunk into the plugin-facing event list, rebasing each
/// offset to the chunk start (see [`chunk_offset`]). Replaces whatever the list held, so each
/// chunk of a split block sees exactly its own events, in order and with their spacing intact.
fn stage_chunk_events(
    queued: &mut [Option<PluginEvent>],
    list: &HostEventList,
    chunk_start: usize,
    frames: usize,
    is_last: bool,
) {
    list.reset_with(queued.iter_mut().filter_map(|slot| {
        let offset = chunk_offset(slot.as_ref()?.sample_offset, chunk_start, frames, is_last)?;
        slot.take().map(|mut event| {
            event.sample_offset = offset;
            event
        })
    }));
}

/// Empty the block's event slots into `list`'s reserve. A slot still full here was never
/// staged, because the block failed part way, and its data buffer goes back to the reserve
/// rather than to the allocator.
fn return_unstaged_events(queued: &mut Vec<Option<PluginEvent>>, list: &HostEventList) {
    for event in queued.drain(..).flatten() {
        list.recycle(event);
    }
}

/// Ordered teardown for a component that has been initialized but whose `PluginImpl` doesn't
/// exist yet.
///
/// Between `IComponent::initialize` returning success and the finished `PluginImpl`, `load` can
/// still fail — and by then the plugin may have spawned threads and registered callbacks.
/// Releasing its interfaces and unloading the module without `terminate()` leaves that code
/// running inside memory the unload is about to unmap. This guard runs the same sequence
/// `Drop for PluginImpl` does, unless [`Self::disarm`] hands the job to the built plugin.
///
/// It holds its own references (COM refcounts), so `load` keeps using the originals as it
/// builds; the extra references are released when the guard drops either way.
struct InitializedComponent {
    component: ComPtr<IComponent>,
    controller: Option<ComPtr<IEditController>>,
    single_component: bool,
    connection: Option<ConnectionPair>,
    #[cfg(target_os = "linux")]
    run_loop: Arc<Mutex<RunLoopRegistry>>,
    armed: bool,
}

impl InitializedComponent {
    #[cfg(target_os = "linux")]
    fn new(component: ComPtr<IComponent>, run_loop: Arc<Mutex<RunLoopRegistry>>) -> Self {
        Self {
            component,
            controller: None,
            single_component: false,
            connection: None,
            run_loop,
            armed: true,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn new(component: ComPtr<IComponent>) -> Self {
        Self {
            component,
            controller: None,
            single_component: false,
            connection: None,
            armed: true,
        }
    }

    /// Record the controller so a later failure disconnects and terminates it too.
    fn attach_controller(
        &mut self,
        controller: Option<ComPtr<IEditController>>,
        single_component: bool,
    ) {
        self.controller = controller;
        self.single_component = single_component;
    }

    fn attach_connection(&mut self, connection: Option<ConnectionPair>) {
        self.connection = connection;
    }

    fn take_connection(&mut self) -> Option<ConnectionPair> {
        self.connection.take()
    }

    /// Cancel the teardown: the finished `PluginImpl` owns the lifecycle from here.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InitializedComponent {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        log::debug!("Plugin load failed after initialize; terminating the component");
        unsafe {
            terminate_component(
                &self.component,
                self.controller.as_ref(),
                self.single_component,
                self.connection.as_ref(),
            );
        }
        #[cfg(target_os = "linux")]
        shutdown_run_loop(&self.run_loop);
    }
}

/// Disconnect and terminate a live component/controller pair, in VST3 order.
///
/// The mirror of the load sequence: break the component↔controller connection, terminate the
/// controller, then terminate the component. Many plugins (dual-component ones especially) rely
/// on `terminate()` to break that link before release and crash without it. A single-component
/// plugin is one object exposed as both halves, so it has no connection pair and is terminated
/// once, as the component.
unsafe fn terminate_component(
    component: &ComPtr<IComponent>,
    controller: Option<&ComPtr<IEditController>>,
    single_component: bool,
    connection: Option<&ConnectionPair>,
) {
    if let Some(connection) = connection {
        connection.disconnect();
    }
    if let Some(controller) = controller {
        if !single_component {
            controller.terminate();
        }
    }
    component.terminate();
}

impl Drop for PluginImpl {
    fn drop(&mut self) {
        // Before anything is torn down: block new `ControlLink` COM calls, clear its shared
        // component/controller handles, and wait for every in-flight `ControlLink` COM call
        // (and its cloned `ComPtr` drop) to finish strictly before `terminate_component()` and
        // module unload.
        self.control.begin_shutdown_and_drain();

        // VST3 teardown order: detach the editor, stop processing, deactivate the component,
        // disconnect the component/controller connection points, terminate the controller and the
        // component, then drop the COM references. Many plugins (dual-component ones especially)
        // rely on `terminate()` to break the controller↔component link before release and crash
        // without it.
        //
        // The editor goes first. A view that is still `attached()` when the controller is
        // terminated — and then merely Released as a field, without `removed()` — leaves the
        // plugin's platform frame and its idle timer alive, pointing at a host window the caller
        // is about to destroy. `open_editor` and `close_editor` pair attach/removed correctly, but
        // a host that drops the plugin with the editor open (or is unwound past its own close)
        // never reaches `close_editor`, so do it here too. It is a no-op when no view is attached.
        let _ = PluginInternal::close_editor(self);

        let _ = self.stop_processing();

        if self.is_active {
            let _ = self.set_component_active(false);
            self.is_active = false;
        }

        // Flush any remaining data-exchange blocks, join the `vst3-data-exchange` worker thread,
        // close any queues the processor left open, and drop the plugin receiver reference BEFORE
        // terminating the component and before `_module` is dropped/unloaded.
        self._host_app.shutdown_data_exchange();

        // Release any pending `IContextMenuTarget` COM pointers before terminating the
        // component/controller so plugin targets are never released after `terminate()`.
        if let Some(ref handler) = self.component_handler {
            handler.clear_context_menus();
        }

        unsafe {
            terminate_component(
                &self.component,
                self.controller.as_ref(),
                self.single_component,
                self.connection.as_ref(),
            );
        }

        // Release any host-context (or stray plug-frame) Linux IRunLoop handlers/timers
        // after `terminate()` has had a chance to unregister them, and strictly BEFORE
        // `_module` is dropped/unloaded so COM `Release()` never runs against an unloaded
        // module and any surviving `ControlLink::service_run_loop` becomes a no-op.
        #[cfg(target_os = "linux")]
        self._host_app.shutdown_run_loop();
    }
}

/// The `ProcessContext.state` flags the host advertises each block: transport playing, with
/// a valid tempo, time signature, continuous sample time, and musical (quarter-note)
/// playhead. The last two are essential — without `kContTimeValid`/`kProjectTimeMusicValid`
/// a spec-conformant plugin treats the advancing `continousTimeSamples`/`projectTimeMusic`
/// (see [`advance_process_context`]) as invalid and ignores it. The `as u32` cast is needed
/// because the `StatesAndFlags_` constants are generated as `i32` on some targets (Windows)
/// and `u32` on others (macOS).
#[cfg(test)]
#[allow(clippy::unnecessary_cast)] // the `as u32` is needed where the constants are i32 (Windows)
const PROCESS_CONTEXT_STATE: u32 = (ProcessContext_::StatesAndFlags_::kPlaying
    | ProcessContext_::StatesAndFlags_::kTempoValid
    | ProcessContext_::StatesAndFlags_::kTimeSigValid
    | ProcessContext_::StatesAndFlags_::kContTimeValid
    | ProcessContext_::StatesAndFlags_::kProjectTimeMusicValid)
    as u32;

/// The `kPlaying` bit on its own, factored out of [`PROCESS_CONTEXT_STATE`] so the playing
/// state can be toggled at runtime without disturbing the validity flags.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::unnecessary_cast)] // the `as u32` is needed where the constant is i32 (Windows)
const PROCESS_CONTEXT_PLAYING: u32 = ProcessContext_::StatesAndFlags_::kPlaying as u32;

#[allow(clippy::unnecessary_cast)] // the constant is i32 on Windows and u32 elsewhere
const PROCESS_CONTEXT_SYSTEM_TIME_VALID: u32 =
    ProcessContext_::StatesAndFlags_::kSystemTimeValid as u32;

/// Normalize raw `IProcessContextRequirements::getProcessContextRequirements()` flags.
///
/// A zero mask (`kNeedNothing`) is treated the same as an absent interface (`None`), because
/// Steinberg's `AudioEffect` / `SingleComponentEffect` base classes expose
/// `IProcessContextRequirements` with `flags == 0` by default. Frameworks such as iPlug2 inherit
/// that default without setting any flags yet still read `ProcessContext::tempo` in `process()`.
fn normalize_process_context_requirements(flags: u32) -> Option<u32> {
    (flags != 0).then_some(flags)
}

#[allow(clippy::unnecessary_cast)]
fn process_context_needs(requirements: Option<u32>, flag: u32) -> bool {
    match requirements {
        Some(requirements) => requirements & flag != 0,
        None => true,
    }
}

/// Populate a VST3 `ProcessContext` from a host-owned [`TransportState`](crate::transport::TransportState)
/// and monotonic `continuous_samples`, honouring both explicit `TransportValidity` flags and any
/// `IProcessContextRequirements` declared by the processor.
#[allow(clippy::unnecessary_cast)]
fn apply_transport_state_to_context(
    ctx: &mut ProcessContext,
    transport: &crate::transport::TransportState,
    requirements: Option<u32>,
    continuous_samples: i64,
) {
    use IProcessContextRequirements_::Flags_ as R;
    use ProcessContext_::StatesAndFlags_ as S;

    let mut state: u32 = 0;
    if transport.playing {
        state |= S::kPlaying as u32;
    }
    if transport.recording {
        state |= S::kRecording as u32;
    }
    if transport.cycle_active {
        state |= S::kCycleActive as u32;
    }

    ctx.projectTimeSamples = transport.project_time_samples;

    if transport.validity.continuous_time
        && process_context_needs(requirements, R::kNeedContinousTimeSamples as u32)
    {
        ctx.continousTimeSamples = continuous_samples;
        state |= S::kContTimeValid as u32;
    } else {
        ctx.continousTimeSamples = 0;
    }

    if let Some(qn) = transport.project_time_music {
        if transport.validity.project_time_music
            && process_context_needs(requirements, R::kNeedProjectTimeMusic as u32)
        {
            ctx.projectTimeMusic = qn;
            state |= S::kProjectTimeMusicValid as u32;
        } else {
            ctx.projectTimeMusic = 0.0;
        }
    } else {
        ctx.projectTimeMusic = 0.0;
    }

    if let Some(bar) = transport.bar_position_music {
        if transport.validity.bar_position
            && process_context_needs(requirements, R::kNeedBarPositionMusic as u32)
        {
            ctx.barPositionMusic = bar;
            state |= S::kBarPositionValid as u32;
        } else {
            ctx.barPositionMusic = 0.0;
        }
    } else {
        ctx.barPositionMusic = 0.0;
    }

    if let Some(cycle) = transport.cycle {
        if transport.validity.cycle
            && process_context_needs(requirements, R::kNeedCycleMusic as u32)
        {
            ctx.cycleStartMusic = cycle.start_music;
            ctx.cycleEndMusic = cycle.end_music;
            state |= S::kCycleValid as u32;
        } else {
            ctx.cycleStartMusic = 0.0;
            ctx.cycleEndMusic = 0.0;
        }
    } else {
        ctx.cycleStartMusic = 0.0;
        ctx.cycleEndMusic = 0.0;
    }

    if let Some(tempo) = transport.tempo {
        if transport.validity.tempo && process_context_needs(requirements, R::kNeedTempo as u32) {
            ctx.tempo = tempo;
            state |= S::kTempoValid as u32;
        } else {
            ctx.tempo = 0.0;
        }
    } else {
        ctx.tempo = 0.0;
    }

    if let Some(ts) = transport.time_signature {
        if transport.validity.time_signature
            && process_context_needs(requirements, R::kNeedTimeSignature as u32)
        {
            ctx.timeSigNumerator = ts.numerator;
            ctx.timeSigDenominator = ts.denominator;
            state |= S::kTimeSigValid as u32;
        } else {
            ctx.timeSigNumerator = 0;
            ctx.timeSigDenominator = 0;
        }
    } else {
        ctx.timeSigNumerator = 0;
        ctx.timeSigDenominator = 0;
    }

    if let Some(sys) = transport.system_time_ns {
        if transport.validity.system_time
            && process_context_needs(requirements, R::kNeedSystemTime as u32)
        {
            ctx.systemTime = sys;
            state |= S::kSystemTimeValid as u32;
        } else {
            ctx.systemTime = 0;
        }
    } else if requirements.is_some()
        && process_context_needs(requirements, R::kNeedSystemTime as u32)
    {
        state |= S::kSystemTimeValid as u32;
    } else {
        ctx.systemTime = 0;
    }

    if let Some(clock) = transport.samples_to_next_clock {
        if transport.validity.clock
            && process_context_needs(requirements, R::kNeedSamplesToNextClock as u32)
        {
            ctx.samplesToNextClock = clock;
            state |= S::kClockValid as u32;
        } else {
            ctx.samplesToNextClock = 0;
        }
    } else {
        ctx.samplesToNextClock = 0;
    }

    ctx.state = state;
}

/// Advance a [`TransportState`](crate::transport::TransportState) and monotonic `continuous_samples`
/// by `frames` samples after a processed chunk/block.
///
/// - `continuous_samples` always advances monotonically (even when stopped, seeking, in preroll,
///   or wrapping a loop).
/// - When `playing` is true, advances `project_time_samples`, `project_time_music` (when a valid
///   tempo is present), wraps into `cycle` when `cycle_active` crosses `cycle.end_music`, updates
///   `bar_position_music` relative to the host's bar origin (preserving meter-change offsets and
///   negative preroll), and advances `samples_to_next_clock`.
fn advance_transport_state(
    transport: &mut crate::transport::TransportState,
    continuous_samples: &mut i64,
    sample_rate: f64,
    frames: i64,
) {
    let advance_frames = frames.max(0);
    *continuous_samples = continuous_samples.saturating_add(advance_frames);

    if let Some(sys) = transport.system_time_ns.as_mut() {
        if sample_rate > 0.0 && advance_frames > 0 {
            let delta_ns = (advance_frames as f64 / sample_rate * 1_000_000_000.0).round() as i64;
            *sys = sys.saturating_add(delta_ns);
        }
    }

    if !transport.playing || advance_frames == 0 {
        return;
    }

    let next_samples = transport
        .project_time_samples
        .saturating_add(advance_frames);
    transport.project_time_samples = next_samples;

    if let (Some(prev_qn), Some(tempo)) = (transport.project_time_music, transport.tempo) {
        if sample_rate > 0.0 && tempo > 0.0 {
            let delta_qn = advance_frames as f64 / sample_rate * (tempo / 60.0);
            let mut next_qn = prev_qn + delta_qn;

            if transport.cycle_active {
                if let Some(cycle) = transport.cycle {
                    if cycle.end_music > cycle.start_music
                        && prev_qn < cycle.end_music
                        && next_qn >= cycle.end_music
                    {
                        let loop_len = cycle.end_music - cycle.start_music;
                        let wrapped_qn =
                            cycle.start_music + (next_qn - cycle.start_music).rem_euclid(loop_len);
                        let wrap_delta_qn = wrapped_qn - next_qn;
                        let wrap_delta_samples =
                            (wrap_delta_qn * 60.0 / tempo * sample_rate).round() as i64;
                        transport.project_time_samples =
                            next_samples.saturating_add(wrap_delta_samples);
                        next_qn = wrapped_qn;
                    }
                }
            }

            transport.project_time_music = Some(next_qn);

            if let (Some(prev_bar), Some(ts)) =
                (transport.bar_position_music, transport.time_signature)
            {
                if ts.is_valid() {
                    let qpb = ts.quarter_notes_per_bar();
                    let bars_crossed = ((next_qn - prev_bar) / qpb).floor();
                    transport.bar_position_music = Some(prev_bar + bars_crossed * qpb);
                }
            }

            if let Some(clock) = transport.samples_to_next_clock.as_mut() {
                let spc = sample_rate * 60.0 / (tempo * 24.0);
                if spc.is_finite() && spc > 0.0 {
                    *clock = (f64::from(*clock) - advance_frames as f64)
                        .rem_euclid(spc)
                        .round() as i32;
                }
            }
        }
    }
}

/// Compute the validity flags for the fields the processor requested. Processors predating
/// IProcessContextRequirements retain the host's complete legacy transport context.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::unnecessary_cast)]
fn process_context_state(requirements: Option<u32>, playing: bool) -> u32 {
    let mut ctx: ProcessContext = unsafe { std::mem::zeroed() };
    let state = crate::transport::TransportState::default().with_playing(playing);
    apply_transport_state_to_context(&mut ctx, &state, requirements, 0);
    ctx.state
}

fn current_system_time_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

/// Advance the transport in a `ProcessContext` by `frames` samples after a processed block.
/// Keeps `continousTimeSamples`/`projectTimeSamples` (and the musical playhead derived from
/// the current tempo) moving so tempo-synced plugins don't see a frozen time-0.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::unnecessary_cast)]
fn advance_process_context(
    ctx: &mut ProcessContext,
    requirements: Option<u32>,
    transport_tempo: f64,
    frames: i64,
) {
    use IProcessContextRequirements_::Flags_ as R;
    let playing = ctx.state & PROCESS_CONTEXT_PLAYING != 0;
    if playing {
        ctx.projectTimeSamples = ctx.projectTimeSamples.saturating_add(frames);
        if ctx.sampleRate > 0.0 {
            ctx.projectTimeMusic += frames as f64 / ctx.sampleRate * (transport_tempo / 60.0);
        }
    }
    if process_context_needs(requirements, R::kNeedContinousTimeSamples as u32) {
        ctx.continousTimeSamples = ctx.continousTimeSamples.saturating_add(frames.max(0));
    }
}

#[cfg(test)]
mod process_buffer_tests {
    use super::*;

    #[test]
    fn propose_default_bus_arrangements_upgrades_only_empty_main_bus_to_stereo() {
        use crate::audio::SpeakerArrangement;

        assert_eq!(
            propose_default_bus_arrangements(&[
                SpeakerArrangement::EMPTY,
                SpeakerArrangement::EMPTY,
                SpeakerArrangement::MONO,
            ]),
            vec![
                SpeakerArrangement::STEREO.raw(),
                SpeakerArrangement::EMPTY.raw(),
                SpeakerArrangement::MONO.raw(),
            ]
        );
        assert_eq!(
            propose_default_bus_arrangements(&[SpeakerArrangement::MONO]),
            vec![SpeakerArrangement::MONO.raw()]
        );
        assert!(propose_default_bus_arrangements(&[]).is_empty());
    }

    #[test]
    fn fill_missing_bus_channels_allocates_stereo_for_active_or_all_empty_main_bus() {
        // Active main bus reporting 0 channels gets stereo; inactive aux with 0 stays 0.
        let mut counts = vec![0, 0];
        fill_missing_bus_channels("output", &mut counts, &[true, false]);
        assert_eq!(counts, vec![2, 0]);

        // Even when no bus is marked active and none advertise channels, bus 0 gets stereo so
        // the plugin still receives valid backing storage.
        let mut all_empty = vec![0, 0];
        fill_missing_bus_channels("output", &mut all_empty, &[false, false]);
        assert_eq!(all_empty, vec![2, 0]);

        // Already-populated buses are untouched, while an active empty aux bus gets stereo.
        let mut mixed = vec![2, 0, 0];
        fill_missing_bus_channels("output", &mut mixed, &[true, true, false]);
        assert_eq!(mixed, vec![2, 2, 0]);

        // Zero-bus plugins (e.g. synth inputs) remain empty.
        let mut none: Vec<i32> = Vec::new();
        fill_missing_bus_channels("input", &mut none, &[]);
        assert!(none.is_empty());
    }

    fn buses(channels: &[i32]) -> Vec<AudioBusBuffers> {
        channels
            .iter()
            .map(|&num_channels| {
                let mut bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
                bus.numChannels = num_channels;
                bus
            })
            .collect()
    }

    /// An inactive bus gets a full channel-pointer array of real addresses, all its side's one
    /// scratch block, so a plugin that clears every declared bus writes into memory; sample
    /// storage is allocated for active channels only.
    #[test]
    fn typed_buffers_point_inactive_buses_at_one_scratch_block() {
        let inputs = buses(&[2, 1, 4]);
        let outputs = buses(&[2, 2, 2]);
        let mut samples = build_typed_sample_buffers::<f64>(
            32,
            &inputs,
            &[true, false, true],
            &outputs,
            &[true, false],
        );

        assert_eq!(samples.inputs.len(), 6);
        assert_eq!(
            samples
                .input_channel_ptrs
                .0
                .iter()
                .map(Vec::len)
                .collect::<Vec<_>>(),
            [2, 1, 4]
        );
        let input_scratch = samples.input_scratch.as_mut_ptr();
        assert!(samples.input_channel_ptrs.0[1]
            .iter()
            .all(|&p| p == input_scratch));
        assert!(samples.input_channel_ptrs.0[0]
            .iter()
            .chain(&samples.input_channel_ptrs.0[2])
            .all(|&p| !p.is_null() && p != input_scratch));
        assert_eq!(samples.outputs.len(), 2);
        assert_eq!(samples.output_scratch.len(), 32);
        let output_scratch = samples.output_scratch.as_mut_ptr();
        assert!(samples.output_channel_ptrs.0[1]
            .iter()
            .chain(&samples.output_channel_ptrs.0[2])
            .all(|&p| p == output_scratch));
        assert_ne!(output_scratch, input_scratch);
    }

    #[test]
    fn sample64_storage_converts_to_and_from_the_public_f32_buffers() {
        let mut storage = HostSampleBuffers::F64(build_typed_sample_buffers(
            4,
            &buses(&[1]),
            &[true],
            &buses(&[1]),
            &[true],
        ));
        storage.copy_inputs_from(&[vec![0.25, -0.5, 1.0, 0.0]], 0, 4);
        let HostSampleBuffers::F64(samples) = &mut storage else {
            unreachable!()
        };
        assert_eq!(samples.inputs[0], [0.25, -0.5, 1.0, 0.0]);
        samples.outputs[0].copy_from_slice(&[0.5, -0.25, 2.0, 0.0]);
        let mut outputs = vec![vec![0.0; 4]];
        let output_buses = buses(&[1]);
        storage.copy_outputs_to(&mut outputs, 0, 4, &output_buses, &[true]);
        assert_eq!(outputs[0], [0.5, -0.25, 2.0, 0.0]);
    }

    #[test]
    fn bus_buffers_route_active_buses_without_flattening_inactive_slots() {
        let input_buses = buses(&[2, 1, 1]);
        let output_buses = buses(&[1, 2, 1]);
        let active = [true, false, true];
        let mut storage = HostSampleBuffers::F32(build_typed_sample_buffers(
            4,
            &input_buses,
            &active,
            &output_buses,
            &active,
        ));
        let inputs = vec![
            AudioBusBuffer {
                active: true,
                channels: vec![vec![1.0; 4], vec![2.0; 4]],
            },
            AudioBusBuffer {
                active: false,
                channels: vec![vec![99.0; 4]],
            },
            AudioBusBuffer {
                active: true,
                channels: vec![vec![3.0; 4]],
            },
        ];
        storage.copy_inputs_from_buses(&inputs, 0, 4, &input_buses, &active);
        let HostSampleBuffers::F32(samples) = &mut storage else {
            unreachable!()
        };
        assert_eq!(samples.inputs[0], [1.0; 4]);
        assert_eq!(samples.inputs[1], [2.0; 4]);
        assert_eq!(samples.inputs[2], [3.0; 4]);

        samples.outputs[0].fill(4.0);
        samples.outputs[1].fill(5.0);
        let mut outputs = vec![
            AudioBusBuffer::new(1, 4, true),
            AudioBusBuffer::new(2, 4, false),
            AudioBusBuffer::new(1, 4, true),
        ];
        outputs[1].channels[0].fill(99.0);
        outputs[1].channels[1].fill(99.0);
        storage.copy_outputs_to_buses(&mut outputs, 0, 4, &output_buses, &active);
        assert_eq!(outputs[0].channels[0], [4.0; 4]);
        assert_eq!(outputs[1].channels[0], [0.0; 4]);
        assert_eq!(outputs[1].channels[1], [0.0; 4]);
        assert_eq!(outputs[2].channels[0], [5.0; 4]);
    }

    #[test]
    fn silence_flags_are_computed_per_bus_and_inactive_slots_are_silent() {
        let mut storage = HostSampleBuffers::F32(build_typed_sample_buffers(
            4,
            &buses(&[2, 1]),
            &[true, false],
            &buses(&[2]),
            &[true],
        ));
        storage.copy_inputs_from(&[vec![0.0, 0.0, 0.0, 0.0], vec![0.0, 0.5, 0.0, 0.0]], 0, 4);
        let mut input_buses = buses(&[2, 1]);
        storage.update_input_silence_flags(&mut input_buses, &[true, false], 4);
        assert_eq!(input_buses[0].silenceFlags, 0b01);
        assert_eq!(input_buses[1].silenceFlags, 0b1);
    }

    #[test]
    fn plugin_output_silence_flags_zero_only_the_declared_channels() {
        let mut storage = HostSampleBuffers::F32(build_typed_sample_buffers(
            4,
            &[],
            &[],
            &buses(&[2]),
            &[true],
        ));
        let HostSampleBuffers::F32(samples) = &mut storage else {
            unreachable!()
        };
        samples.outputs[0].copy_from_slice(&[0.5, 0.5, 0.5, 0.5]);
        samples.outputs[1].copy_from_slice(&[0.25, 0.25, 0.25, 0.25]);
        let mut output_buses = buses(&[2]);
        output_buses[0].silenceFlags = 0b01;
        storage.update_output_silence_flags(&mut output_buses, &[true], 4);
        assert_eq!(output_buses[0].silenceFlags, 0b01);

        let mut outputs = vec![vec![9.0; 4], vec![9.0; 4]];
        storage.copy_outputs_to(&mut outputs, 0, 4, &output_buses, &[true]);
        assert_eq!(outputs[0], [0.0; 4]);
        assert_eq!(outputs[1], [0.25; 4]);
    }

    #[test]
    fn actually_zero_output_is_marked_silent_even_when_plugin_omits_the_flag() {
        let mut storage = HostSampleBuffers::F64(build_typed_sample_buffers(
            4,
            &[],
            &[],
            &buses(&[2]),
            &[true],
        ));
        let HostSampleBuffers::F64(samples) = &mut storage else {
            unreachable!()
        };
        samples.outputs[0].fill(0.0);
        samples.outputs[1].fill(1.0);
        let mut output_buses = buses(&[2]);
        prepare_output_silence_flags(&mut output_buses, &[true]);
        storage.update_output_silence_flags(&mut output_buses, &[true], 4);
        assert_eq!(output_buses[0].silenceFlags, 0b01);
    }

    #[test]
    fn zero_sample_flush_hides_then_restores_all_audio_buses() {
        let mut input_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        let mut output_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        let mut process_data: ProcessData = unsafe { std::mem::zeroed() };
        process_data.numInputs = 1;
        process_data.numOutputs = 1;
        process_data.inputs = &mut input_bus;
        process_data.outputs = &mut output_bus;
        let original_inputs = process_data.inputs;
        let original_outputs = process_data.outputs;

        let saved = hide_audio_io_for_zero_sample(&mut process_data, 0);
        assert_eq!(process_data.numInputs, 0);
        assert_eq!(process_data.numOutputs, 0);
        assert!(process_data.inputs.is_null());
        assert!(process_data.outputs.is_null());

        restore_process_audio_io(&mut process_data, saved);
        assert_eq!(process_data.numInputs, 1);
        assert_eq!(process_data.numOutputs, 1);
        assert_eq!(process_data.inputs, original_inputs);
        assert_eq!(process_data.outputs, original_outputs);
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    #[allow(clippy::unnecessary_cast)] // `as u32` needed where the constants are i32 (Windows)
    fn process_context_state_advertises_playhead_validity() {
        // The advancing continous/musical playhead is only honored by conformant plugins if
        // its validity flags are set.
        use ProcessContext_::StatesAndFlags_ as F;
        assert_ne!(PROCESS_CONTEXT_STATE & F::kPlaying as u32, 0);
        assert_ne!(PROCESS_CONTEXT_STATE & F::kTempoValid as u32, 0);
        assert_ne!(PROCESS_CONTEXT_STATE & F::kTimeSigValid as u32, 0);
        assert_ne!(PROCESS_CONTEXT_STATE & F::kContTimeValid as u32, 0);
        assert_ne!(PROCESS_CONTEXT_STATE & F::kProjectTimeMusicValid as u32, 0);
    }

    #[test]
    #[allow(clippy::unnecessary_cast)] // `as u32` needed where the constants are i32 (Windows)
    fn process_context_state_toggles_playing_without_disturbing_validity() {
        use ProcessContext_::StatesAndFlags_ as F;
        let playing = process_context_state(None, true);
        let stopped = process_context_state(None, false);
        // kPlaying tracks the playing flag.
        assert_ne!(playing & F::kPlaying as u32, 0);
        assert_eq!(stopped & F::kPlaying as u32, 0);
        // The validity flags survive in both states.
        for flag in [
            F::kTempoValid as u32,
            F::kTimeSigValid as u32,
            F::kContTimeValid as u32,
            F::kProjectTimeMusicValid as u32,
        ] {
            assert_ne!(playing & flag, 0);
            assert_ne!(stopped & flag, 0);
        }
    }

    #[test]
    fn advance_moves_playhead_and_musical_time() {
        let mut ctx: ProcessContext = unsafe { std::mem::zeroed() };
        ctx.sampleRate = 48_000.0;
        ctx.tempo = 120.0;
        ctx.state = PROCESS_CONTEXT_PLAYING;
        // One second of audio at 48 kHz in 512-sample blocks.
        let blocks = 48_000 / 512;
        for _ in 0..blocks {
            advance_process_context(&mut ctx, None, 120.0, 512);
        }
        let advanced = (blocks * 512) as i64;
        assert_eq!(ctx.projectTimeSamples, advanced);
        assert_eq!(ctx.continousTimeSamples, advanced);
        // ~0.992 s elapsed at 120 BPM → ~1.98 quarter notes; just assert it moved forward.
        assert!(ctx.projectTimeMusic > 1.9 && ctx.projectTimeMusic < 2.1);
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn explicit_requirements_advertise_only_requested_fields() {
        use IProcessContextRequirements_::Flags_ as R;
        use ProcessContext_::StatesAndFlags_ as S;
        let requirements = R::kNeedTempo as u32 | R::kNeedContinousTimeSamples as u32;
        let state = process_context_state(Some(requirements), true);
        assert_ne!(state & S::kTempoValid as u32, 0);
        assert_ne!(state & S::kContTimeValid as u32, 0);
        assert_ne!(state & S::kPlaying as u32, 0);
        assert_eq!(state & S::kTimeSigValid as u32, 0);
        assert_eq!(state & S::kProjectTimeMusicValid as u32, 0);
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn zero_requirements_fall_back_to_legacy_context() {
        use IProcessContextRequirements_::Flags_ as R;
        use ProcessContext_::StatesAndFlags_ as S;
        // Steinberg's `SingleComponentEffect` / `AudioEffect` base classes return 0 by default.
        let reqs = normalize_process_context_requirements(0);
        assert_eq!(reqs, None);
        assert!(process_context_needs(reqs, R::kNeedTempo as u32));
        let state = process_context_state(reqs, true);
        assert_ne!(state & S::kTempoValid as u32, 0);
        assert_ne!(state & S::kTimeSigValid as u32, 0);
        assert_ne!(state & S::kPlaying as u32, 0);

        // Explicit non-zero flags remain preserved.
        let explicit = R::kNeedTempo as u32;
        assert_eq!(
            normalize_process_context_requirements(explicit),
            Some(explicit)
        );
    }
}

#[cfg(test)]
mod chunked_block_tests {
    use super::*;
    use crate::internal::com_implementations::create_event_list;

    /// A block that fails part way leaves events in its slots; a reserved SysEx buffer among
    /// them goes back to the reserve, not to the allocator.
    #[test]
    fn an_unstaged_sysex_buffer_returns_to_the_reserve() {
        let list = HostEventList::new();
        list.reserve_payloads(1, 8);
        assert!(list.add_data_from_slice(0, 0, 0, &[0xf0, 1, 0xf7]));
        let mut slots = Vec::with_capacity(4);
        list.take_into_slots(&mut slots);
        assert!(
            !list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]),
            "the reserve is out"
        );

        return_unstaged_events(&mut slots, &list);
        assert!(slots.is_empty());
        assert!(
            list.add_data_from_slice(0, 0, 0, &[0xf0, 0xf7]),
            "the buffer came back"
        );
    }

    fn note_on_at(offset: i32, pitch: i16) -> PluginEvent {
        PluginEvent {
            bus_index: 0,
            sample_offset: offset,
            ppq_position: 0.0,
            flags: 0,
            data: crate::midi::PluginEventData::NoteOn {
                channel: 0,
                pitch,
                tuning: 0.0,
                velocity: 1.0,
                length: 0,
                note_id: -1,
            },
        }
    }

    /// Read back what the plugin would see: `(sampleOffset, pitch)` per staged event.
    fn staged(list: &HostEventList) -> Vec<(i32, i16)> {
        let mut out = Vec::new();
        list.drain_each(|e| {
            let crate::midi::PluginEventData::NoteOn { pitch, .. } = e.data else {
                panic!("expected note on");
            };
            out.push((e.sample_offset, pitch))
        });
        out
    }

    /// A device block larger than the configured block size is split into chunks, and each
    /// queued event has to land in the chunk that actually contains its offset — rebased to
    /// that chunk. Routing everything to chunk 0 (clamped to its end) fires late events ~20 ms
    /// early and collapses the spacing between them.
    #[test]
    fn events_are_routed_to_the_chunk_that_contains_them() {
        // A 2048-frame device block processed in 512-frame chunks.
        let mut queued = [
            Some(note_on_at(0, 60)),    // chunk 0, offset 0
            Some(note_on_at(100, 61)),  // chunk 0, offset 100
            Some(note_on_at(512, 62)),  // chunk 1, offset 0 (first sample of the chunk)
            Some(note_on_at(1500, 63)), // chunk 2, offset 476
        ];
        let list = create_event_list();

        stage_chunk_events(&mut queued, &list, 0, 512, false);
        assert_eq!(staged(&list), vec![(0, 60), (100, 61)]);

        stage_chunk_events(&mut queued, &list, 512, 512, false);
        assert_eq!(staged(&list), vec![(0, 62)]);

        stage_chunk_events(&mut queued, &list, 1024, 512, false);
        assert_eq!(staged(&list), vec![(476, 63)]);

        // The final chunk holds nothing: every event was delivered exactly once, earlier.
        stage_chunk_events(&mut queued, &list, 1536, 512, true);
        assert_eq!(staged(&list), Vec::new());
    }

    /// Offsets past the end of the caller's block still have to sound; they collapse into the
    /// last chunk rather than being dropped (the pre-split behaviour, preserved).
    #[test]
    fn offsets_past_the_block_land_in_the_final_chunk() {
        let mut queued = [Some(note_on_at(9_000, 64)), Some(note_on_at(-5, 65))];
        let list = create_event_list();

        // A non-final chunk ignores the overshoot; the negative offset is treated as 0.
        stage_chunk_events(&mut queued, &list, 0, 512, false);
        assert_eq!(staged(&list), vec![(0, 65)]);

        // The final chunk absorbs it at its last sample.
        stage_chunk_events(&mut queued, &list, 512, 512, true);
        assert_eq!(staged(&list), vec![(511, 64)]);
    }

    /// A block that fits in one chunk keeps the old semantics: exact offsets inside the block,
    /// anything past the end clamped to its last sample.
    #[test]
    fn single_chunk_block_clamps_to_its_own_length() {
        let mut queued = [
            Some(note_on_at(0, 60)),
            Some(note_on_at(200, 61)),
            Some(note_on_at(999, 62)),
        ];
        let list = create_event_list();

        stage_chunk_events(&mut queued, &list, 0, 256, true);
        assert_eq!(staged(&list), vec![(0, 60), (200, 61), (255, 62)]);
    }

    #[test]
    fn chunk_offset_maps_each_offset_once() {
        // Every offset in a 3-chunk block belongs to exactly one chunk.
        let chunks = [
            (0usize, 512usize, false),
            (512, 512, false),
            (1024, 512, true),
        ];
        for offset in [0, 1, 511, 512, 1023, 1024, 1535] {
            let hits: Vec<_> = chunks
                .iter()
                .filter_map(|&(start, frames, last)| {
                    chunk_offset(offset, start, frames, last).map(|o| (start, o))
                })
                .collect();
            assert_eq!(hits.len(), 1, "offset {offset} routed to {hits:?}");
            let (start, rebased) = hits[0];
            assert_eq!(start as i32 + rebased, offset);
        }
    }
}

#[cfg(test)]
mod output_midi_tests {
    use super::*;

    fn blank_event() -> Event {
        unsafe { std::mem::zeroed() }
    }

    #[test]
    fn converts_note_on() {
        let mut e = blank_event();
        e.r#type = kNoteOnEvent as u16;
        e.__field0.noteOn.channel = 0;
        e.__field0.noteOn.pitch = 60;
        e.__field0.noteOn.velocity = 1.0;
        assert_eq!(
            event_to_midi(&e),
            Some(MidiEvent::NoteOn {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 127
            })
        );
    }

    #[test]
    fn converts_note_off() {
        let mut e = blank_event();
        e.r#type = kNoteOffEvent as u16;
        e.__field0.noteOff.channel = 1;
        e.__field0.noteOff.pitch = 64;
        e.__field0.noteOff.velocity = 0.0;
        assert_eq!(
            event_to_midi(&e),
            Some(MidiEvent::NoteOff {
                channel: MidiChannel::Ch2,
                note: 64,
                velocity: 0
            })
        );
    }

    #[test]
    fn converts_legacy_cc_and_pitchbend() {
        // A plain CC.
        let mut cc = blank_event();
        cc.r#type = kLegacyMIDICCOutEvent as u16;
        cc.__field0.midiCCOut.controlNumber = 1; // mod wheel
        cc.__field0.midiCCOut.channel = 0;
        cc.__field0.midiCCOut.value = 64;
        assert_eq!(
            event_to_midi(&cc),
            Some(MidiEvent::ControlChange {
                channel: MidiChannel::Ch1,
                controller: 1,
                value: 64
            })
        );

        // Pitch bend round-trips the 14-bit value (LSB in value, MSB in value2).
        let mut pb = blank_event();
        pb.r#type = kLegacyMIDICCOutEvent as u16;
        pb.__field0.midiCCOut.controlNumber = ControllerNumbers_::kPitchBend as u8;
        pb.__field0.midiCCOut.channel = 0;
        pb.__field0.midiCCOut.value = (10000 & 0x7F) as std::os::raw::c_char;
        pb.__field0.midiCCOut.value2 = ((10000 >> 7) & 0x7F) as std::os::raw::c_char;
        assert_eq!(
            event_to_midi(&pb),
            Some(MidiEvent::PitchBend {
                channel: MidiChannel::Ch1,
                value: 10000
            })
        );
    }

    #[test]
    fn ignores_unknown_event_types() {
        let mut e = blank_event();
        e.r#type = 9999;
        assert_eq!(event_to_midi(&e), None);
    }

    /// MIDI's velocity-0 note-on is a note-off alias, and VST3 has no running status to express
    /// it. Emitting a zero-velocity `kNoteOnEvent` leaves the plugin sounding the voice while
    /// the host's note tracker has already counted the release, so `midi_panic` cannot clear it.
    #[test]
    fn velocity_zero_note_on_is_written_as_a_note_off() {
        let mut e = blank_event();
        let released = write_midi_note_on(&mut e, MidiChannel::Ch1, 60, 0);
        assert!(released);
        assert_eq!(
            event_to_midi(&e),
            Some(MidiEvent::NoteOff {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 0
            })
        );
    }

    #[test]
    fn ordinary_note_on_is_written_as_a_note_on() {
        let mut e = blank_event();
        let released = write_midi_note_on(&mut e, MidiChannel::Ch2, 64, 127);
        assert!(!released);
        assert_eq!(
            event_to_midi(&e),
            Some(MidiEvent::NoteOn {
                channel: MidiChannel::Ch2,
                note: 64,
                velocity: 127
            })
        );
    }

    #[test]
    fn note_off_keeps_its_release_velocity() {
        let mut e = blank_event();
        write_note_off_event(&mut e, MidiChannel::Ch1, 60, 64);
        assert_eq!(
            event_to_midi(&e),
            Some(MidiEvent::NoteOff {
                channel: MidiChannel::Ch1,
                note: 60,
                velocity: 64
            })
        );
    }
}

#[cfg(test)]
mod midi_mapping_cache_tests {
    use super::*;

    /// The mapping table is `buses × 16 × 131` entries, so the bus count a plugin reports sizes
    /// a host allocation. An implausible (or hostile) count must not be taken at face value.
    #[test]
    fn bus_count_is_clamped_to_a_sane_range() {
        assert_eq!(midi_mapping_bus_count(-1), 0);
        assert_eq!(midi_mapping_bus_count(0), 0);
        assert_eq!(midi_mapping_bus_count(1), 1);
        assert_eq!(midi_mapping_bus_count(i32::MAX), MAX_MIDI_MAPPING_BUSES);
    }

    #[test]
    fn mapping_table_includes_vst3_program_change_controller() {
        let mut cache = MidiMappingCache {
            buses: 1,
            assignments: vec![None; MIDI_CHANNEL_COUNT * MIDI_CONTROLLER_COUNT],
            ..Default::default()
        };
        let controller = ControllerNumbers_::kCtrlProgramChange as u16;
        let index = cache
            .index(0, MidiChannel::Ch16.as_index() as i16, controller)
            .expect("program change must fit in the MIDI mapping table");
        cache.assignments[index] = Some(42);

        assert_eq!(cache.get(0, 15, controller), Some(42));
    }

    fn shared() -> Arc<ControlShared> {
        Arc::new(ControlShared {
            controller: Mutex::new(None),
            deferred: Arc::new(ArrayQueue::new(4)),
            param_mirror: Arc::new(ParameterMirror::default()),
            is_processing: Arc::new(AtomicBool::new(false)),
            in_process_call: Arc::new(AtomicBool::new(false)),
            data_exchange: crate::internal::data_exchange::DataExchangeState::new(),
            dirty: Arc::new(AtomicBool::new(false)),
            notifications: Arc::new(Mutex::new(Vec::new())),
            spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
            units_stale: AtomicBool::new(false),
            component: Mutex::new(None),
            restart: Arc::new(AtomicI32::new(0)),
            lifecycle: AtomicI32::new(0),
            stale: AtomicU8::new(0),
            generation: AtomicU64::new(0),
            control_thread: thread::current().id(),
            editor: EditorShared::unattached(),
            class_uid: String::new(),
            single_component: false,
            call_gate: ControlCallGate::new(),
        })
    }

    fn rebuild(shared: &Arc<ControlShared>, generation: u64, buses: usize) -> CacheRebuild {
        CacheRebuild {
            marks: RebuildMarks {
                shared: Arc::clone(shared),
                wanted: DirtyCaches::BOTH,
                installed: false,
            },
            generation,
            midi_buses: Some(buses),
        }
    }

    /// A rebuild built on the control thread is swapped in, and the install hands the old
    /// tables back for the caller to drop after its lock rather than freeing them under it.
    /// Breaks by an install that drops the built tables, frees the old ones itself, or clears a
    /// stale mark a restart left while the tables were built.
    #[test]
    fn an_install_swaps_the_built_tables_in_and_hands_the_old_ones_back() {
        let shared = shared();
        let mut midi = MidiMappingCache::default();
        let mut programs = vec![ProgramChangeMapping {
            unit_id: 0,
            param_id: 7,
            program_count: 2,
        }];
        let mut generations = CacheGenerations::default();
        let built = rebuild(&shared, shared.issue_generation(), 2).build();
        // A restart marked the map stale again while it was built.
        shared
            .restart
            .fetch_or(RestartFlags_::kMidiCCAssignmentChanged, Ordering::AcqRel);
        shared.take_restart_flags();
        let replaced = install_tables(&mut midi, &mut programs, &mut generations, built);
        assert_eq!(midi.buses, 2, "the built map was not installed");
        assert_eq!(
            midi.assignments.len(),
            2 * MIDI_CHANNEL_COUNT * MIDI_CONTROLLER_COUNT
        );
        assert!(
            programs.is_empty(),
            "the built program table was not installed"
        );
        assert_eq!(
            replaced._tables.program_change.as_deref().map(<[_]>::len),
            Some(1),
            "the old program table was not handed back"
        );
        assert_eq!(
            replaced._tables.midi_mapping.as_ref().map(|m| m.buses),
            Some(0),
            "the old map was not handed back"
        );
        let dirty = shared.take_stale();
        assert!(
            dirty.midi_mapping,
            "the install cleared a mark left meanwhile"
        );
        assert!(!dirty.program_change);
    }

    /// A restart the control link takes that renames parameters or reloads the component leaves
    /// the unit cache stale for the `Plugin`, as taking the flags through the `Plugin` clears it.
    /// Breaks by a link take that forgets the cache, or one that marks it for an unrelated flag.
    #[test]
    fn a_restart_the_link_takes_marks_the_unit_cache_stale() {
        let shared = shared();
        for (flag, stale) in [
            (RestartFlags_::kParamTitlesChanged, true),
            (RestartFlags_::kReloadComponent, true),
            (RestartFlags_::kLatencyChanged, false),
        ] {
            shared.restart.fetch_or(flag, Ordering::AcqRel);
            shared.take_restart_flags();
            assert_eq!(shared.take_units_stale(), stale, "restart flag {flag:#x}");
        }
    }

    /// Two unit reads after a stale mark query the plugin once: the first finds no cache and
    /// takes the mark, the second is served the units the first cached. Breaks by a read that
    /// leaves the mark, which re-queries the whole program list on every read until another
    /// control-thread call takes it.
    #[test]
    fn two_unit_reads_after_a_stale_mark_query_the_plugin_once() {
        let shared = shared();
        let root = crate::plugin::PluginUnit {
            id: 0,
            parent_id: -1,
            name: "Root".to_string(),
            program_list_id: None,
            programs: Vec::new(),
            program_attributes: Vec::new(),
        };
        let cache = Mutex::new(Some(vec![root.clone()]));
        assert_eq!(
            fresh_cached_units(&shared, &cache),
            Some(vec![root.clone()])
        );

        shared
            .restart
            .fetch_or(RestartFlags_::kParamTitlesChanged, Ordering::AcqRel);
        shared.take_link_restart_flags();
        assert_eq!(
            fresh_cached_units(&shared, &cache),
            None,
            "the mark was ignored"
        );
        // The read queries the plugin and caches what it found.
        *cache.lock().unwrap() = Some(vec![root.clone()]);
        assert_eq!(
            fresh_cached_units(&shared, &cache),
            Some(vec![root]),
            "the second read queried the plugin again"
        );
    }

    /// A latency or IO restart the control link takes is kept, once, for the `Plugin` to apply;
    /// one the `Plugin` takes itself, and any other flag, is not. Breaks by a link take that
    /// leaves the lifecycle restarts to nobody, keeps an unrelated flag, or keeps them twice.
    #[test]
    fn a_lifecycle_restart_the_link_takes_is_kept_for_the_plugin_once() {
        let shared = shared();
        let lifecycle = RestartFlags_::kLatencyChanged | RestartFlags_::kIoChanged;
        shared.restart.fetch_or(
            lifecycle | RestartFlags_::kParamTitlesChanged,
            Ordering::AcqRel,
        );
        assert_eq!(
            shared.take_link_restart_flags().bits(),
            lifecycle | RestartFlags_::kParamTitlesChanged,
            "the link reports every flag"
        );
        assert_eq!(shared.take_lifecycle_restarts(), lifecycle);
        assert_eq!(shared.take_lifecycle_restarts(), 0, "kept twice");

        shared.restart.fetch_or(lifecycle, Ordering::AcqRel);
        shared.take_restart_flags();
        assert_eq!(
            shared.take_lifecycle_restarts(),
            0,
            "the Plugin's own take was kept for it"
        );
    }

    /// A restart the control link takes marks the tables its flags name, and the rebuild the link
    /// takes clears the marks and is issued a newer generation than any before; a restart flagged
    /// while that rebuild is built leaves its mark through the install, so the next take rebuilds
    /// again, newer, and that table replaces the first. Breaks by a link take that marks nothing,
    /// one that leaves the marks for a second take, an install that clears a mark, or a
    /// generation issued twice.
    #[test]
    fn a_restart_flagged_while_the_links_rebuild_is_built_is_rebuilt_after_it() {
        let shared = shared();
        let mut midi = MidiMappingCache::default();
        let mut programs = Vec::new();
        let mut generations = CacheGenerations::default();
        shared
            .restart
            .fetch_or(RestartFlags_::kMidiCCAssignmentChanged, Ordering::AcqRel);
        let flags = shared.take_restart_flags();
        assert_eq!(flags.bits(), RestartFlags_::kMidiCCAssignmentChanged);
        assert_eq!(
            shared.restart.load(Ordering::Acquire),
            0,
            "the flags are taken"
        );
        let first = shared.take_rebuild_sized(|| 1).expect("the map is stale");
        assert_eq!(first.midi_buses, Some(1));
        assert!(
            !first.marks.wanted.program_change,
            "only the map was marked"
        );
        assert!(
            shared.take_rebuild_sized(|| 1).is_none(),
            "the take left its marks"
        );

        // The plugin restarts while the first rebuild is built.
        shared
            .restart
            .fetch_or(RestartFlags_::kParamTitlesChanged, Ordering::AcqRel);
        shared.take_restart_flags();
        let first_generation = first.generation;
        drop(install_tables(
            &mut midi,
            &mut programs,
            &mut generations,
            first.build(),
        ));
        assert_eq!(midi.buses, 1, "the first rebuild was installed");

        let second = shared
            .take_rebuild_sized(|| 2)
            .expect("the restart's mark survived the install");
        assert!(second.generation > first_generation);
        assert_eq!(second.midi_buses, Some(2));
        assert!(second.marks.wanted.program_change);
        drop(install_tables(
            &mut midi,
            &mut programs,
            &mut generations,
            second.build(),
        ));
        assert_eq!(midi.buses, 2, "the newer rebuild replaced the first");
    }

    /// A rebuild dropped before its install, taken or built, leaves its tables stale for the next
    /// take, as a host's early return or failed `try_lock` drops one; so do tables handed back
    /// uninstalled. Breaks by marks lost with the rebuild, which leave MIDI routed by stale
    /// tables until something marks them again.
    #[test]
    fn a_rebuild_dropped_before_its_install_leaves_its_tables_stale() {
        let shared = shared();
        shared.mark_stale(DirtyCaches::BOTH);
        drop(
            shared
                .take_rebuild_sized(|| 1)
                .expect("both tables are stale"),
        );
        let taken = shared
            .take_rebuild_sized(|| 1)
            .expect("the dropped take left its tables stale");
        assert_eq!(taken.midi_buses, Some(1));
        assert!(taken.marks.wanted.program_change);

        drop(taken.build());
        let rebuilt = shared
            .take_rebuild_sized(|| 1)
            .expect("the dropped build left its tables stale");
        drop(ReplacedCaches::from(rebuilt.build()));
        let handed_back = shared
            .take_rebuild_sized(|| 1)
            .expect("tables handed back uninstalled left their tables stale");

        let mut midi = MidiMappingCache::default();
        let mut programs = Vec::new();
        let mut generations = CacheGenerations::default();
        drop(install_tables(
            &mut midi,
            &mut programs,
            &mut generations,
            handed_back.build(),
        ));
        assert!(
            shared.take_rebuild_sized(|| 1).is_none(),
            "an installed rebuild marked its tables stale again"
        );
    }

    /// A rebuild finished after a newer one was installed is handed back, not installed, and a
    /// rebuild off the control thread builds nothing and leaves both tables stale. Breaks by an
    /// install that ignores the generation, or one that forgets a table it could not build.
    #[test]
    fn an_older_or_unbuilt_rebuild_installs_nothing() {
        let shared = shared();
        let mut midi = MidiMappingCache::default();
        let mut programs = Vec::new();
        let mut generations = CacheGenerations::default();
        let older = rebuild(&shared, shared.issue_generation(), 1).build();
        let newer = rebuild(&shared, shared.issue_generation(), 3).build();
        drop(install_tables(
            &mut midi,
            &mut programs,
            &mut generations,
            newer,
        ));
        let replaced = install_tables(&mut midi, &mut programs, &mut generations, older);
        assert_eq!(midi.buses, 3, "an older map replaced a newer one");
        assert_eq!(replaced._tables.midi_mapping.map(|m| m.buses), Some(1));
        let dirty = shared.take_stale();
        assert!(!dirty.midi_mapping && !dirty.program_change);

        let off_thread = thread::scope(|s| {
            s.spawn(|| rebuild(&shared, shared.issue_generation(), 4).build())
                .join()
                .unwrap()
        });
        assert!(
            off_thread.tables.midi_mapping.is_none(),
            "a map was built off the thread"
        );
        drop(install_tables(
            &mut midi,
            &mut programs,
            &mut generations,
            off_thread,
        ));
        assert_eq!(midi.buses, 3);
        let dirty = shared.take_stale();
        assert!(
            dirty.midi_mapping && dirty.program_change,
            "an unbuilt table was not left stale"
        );
    }
}

#[cfg(test)]
mod editor_scale_tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
    use vst3::Class;

    /// A view that implements `IPlugViewContentScaleSupport` and declines the factor, which is
    /// what JUCE editors do on macOS.
    struct DecliningScaleView {
        calls: Arc<AtomicUsize>,
        result: Arc<AtomicI32>,
    }

    impl Class for DecliningScaleView {
        type Interfaces = (IPlugView, IPlugViewContentScaleSupport);
    }

    impl IPlugViewTrait for DecliningScaleView {
        unsafe fn isPlatformTypeSupported(&self, _type: FIDString) -> tresult {
            kResultOk
        }
        unsafe fn attached(&self, _parent: *mut std::ffi::c_void, _type: FIDString) -> tresult {
            kResultOk
        }
        unsafe fn removed(&self) -> tresult {
            kResultOk
        }
        unsafe fn onWheel(&self, _distance: f32) -> tresult {
            kResultOk
        }
        unsafe fn onKeyDown(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
            kResultOk
        }
        unsafe fn onKeyUp(&self, _key: char16, _code: int16, _modifiers: int16) -> tresult {
            kResultOk
        }
        unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
            *size = ViewRect {
                left: 0,
                top: 0,
                right: 640,
                bottom: 480,
            };
            kResultOk
        }
        unsafe fn onSize(&self, _new_size: *mut ViewRect) -> tresult {
            kResultOk
        }
        unsafe fn onFocus(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn setFrame(&self, _frame: *mut IPlugFrame) -> tresult {
            kResultOk
        }
        unsafe fn canResize(&self) -> tresult {
            kResultTrue
        }
        unsafe fn checkSizeConstraint(&self, _rect: *mut ViewRect) -> tresult {
            kResultOk
        }
    }

    impl IPlugViewContentScaleSupportTrait for DecliningScaleView {
        unsafe fn setContentScaleFactor(&self, _factor: f32) -> tresult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.load(Ordering::SeqCst)
        }
    }

    fn view(result: i32) -> (ComPtr<IPlugView>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let wrapper = ComWrapper::new(DecliningScaleView {
            calls: Arc::clone(&calls),
            result: Arc::new(AtomicI32::new(result)),
        });
        (wrapper.to_com_ptr::<IPlugView>().expect("view"), calls)
    }

    /// The open path asks every view for its scale factor, and a view that answers
    /// `kResultFalse` has *declined* — which is what JUCE editors do on macOS. Treating a
    /// decline as an error takes "Open GUI" away from every JUCE plugin on the platform, so the
    /// open path must never see one.
    #[test]
    fn a_declined_scale_factor_is_not_an_error() {
        let (view, calls) = view(kResultFalse);
        let accepted = unsafe { set_view_scale_factor(&view, 1.0) };
        assert!(!accepted.expect("a decline is not an error"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_accepted_scale_factor_reports_support() {
        let (view, calls) = view(kResultOk);
        assert!(unsafe { set_view_scale_factor(&view, 2.0) }.expect("accepted"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A nonsensical *request* is still the caller's bug, and stays an error.
    #[test]
    fn a_nonsensical_scale_factor_is_rejected_without_reaching_the_view() {
        let (view, calls) = view(kResultOk);
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(
                unsafe { set_view_scale_factor(&view, bad) }.is_err(),
                "{bad}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod sdk_transport_regressions {
    use super::*;

    #[test]
    fn tempo_changes_preserve_accumulated_beats_and_stop_freezes_project_time() {
        let mut context: ProcessContext = unsafe { std::mem::zeroed() };
        context.sampleRate = 48_000.0;
        context.state = process_context_state(None, true);
        advance_process_context(&mut context, None, 120.0, 480_000);
        assert_eq!(context.projectTimeMusic, 20.0);
        advance_process_context(&mut context, None, 60.0, 48_000);
        assert_eq!(context.projectTimeMusic, 21.0);
        context.state = process_context_state(None, false);
        advance_process_context(&mut context, None, 60.0, 48_000);
        assert_eq!(context.projectTimeMusic, 21.0);
        assert_eq!(context.projectTimeSamples, 528_000);
        assert_eq!(context.continousTimeSamples, 576_000);
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn requesting_unknown_transport_data_never_makes_it_valid() {
        use ProcessContext_::StatesAndFlags_ as S;
        let state = process_context_state(Some(u32::MAX), true);
        for unsupported in [
            S::kBarPositionValid,
            S::kCycleValid,
            S::kClockValid,
            S::kChordValid,
            S::kSmpteValid,
        ] {
            assert_eq!(state & unsupported as u32, 0);
        }
        assert_ne!(state & S::kTempoValid as u32, 0);
    }
}

#[cfg(test)]
mod editor_edit_drain_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    type Edits = Arc<Mutex<Vec<(u32, f64)>>>;

    /// Runs one drain while another thread holds `held`, and returns its answer, or an error
    /// when it has not answered in ten seconds: a drain that waits for the lock fails rather
    /// than hangs, since the holder lets go only after the drain answers or the time is up.
    fn drain_while_held(
        held: &Edits,
        edits: &Edits,
        input: &ParameterChanges,
        stash: &Edits,
    ) -> std::result::Result<bool, mpsc::RecvTimeoutError> {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = {
            let held = Arc::clone(held);
            thread::spawn(move || {
                let _guard = held.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        };
        held_rx.recv().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let answer = thread::scope(|s| {
            s.spawn(|| {
                done_tx
                    .send(drain_editor_edits(edits, input, stash, None))
                    .unwrap()
            });
            let answer = done_rx.recv_timeout(Duration::from_secs(10));
            release_tx.send(()).unwrap();
            answer
        });
        holder.join().unwrap();
        answer
    }

    fn lists(edits: Vec<(u32, f64)>) -> (Edits, ParameterChanges, Edits) {
        let stash = Vec::with_capacity(MAX_EDITOR_FEEDBACK);
        (
            Arc::new(Mutex::new(edits)),
            ParameterChanges::default(),
            Arc::new(Mutex::new(stash)),
        )
    }

    /// The audio thread must not wait for `performEdit`: while the editor's thread holds the
    /// edit list, the drain returns at once and keeps the edits for the next block.
    #[test]
    fn a_held_edit_list_is_skipped_and_drained_the_next_block() {
        let (edits, input, stash) = lists(vec![(7, 0.25), (9, 0.5)]);

        let drained = drain_while_held(&edits, &edits, &input, &stash);
        assert_eq!(drained, Ok(false), "the drain waited on the editor's lock");
        assert_eq!(unsafe { input.getParameterCount() }, 0);
        assert_eq!(
            edits.lock().unwrap().len(),
            2,
            "the edits are kept for the next block"
        );

        assert!(drain_editor_edits(&edits, &input, &stash, None));
        assert_eq!(unsafe { input.getParameterCount() }, 2);
        assert!(edits.lock().unwrap().is_empty());
        assert_eq!(*stash.lock().unwrap(), vec![(7, 0.25), (9, 0.5)]);
    }

    /// The host's display poll holds the stash: the drain neither waits nor hands the
    /// processor an edit it would hand it again next block.
    #[test]
    fn a_held_stash_leaves_every_edit_pending() {
        let (edits, input, stash) = lists(vec![(3, 1.0)]);

        let drained = drain_while_held(&stash, &edits, &input, &stash);
        assert_eq!(
            drained,
            Ok(false),
            "the drain waited on the display poll's lock"
        );
        assert_eq!(unsafe { input.getParameterCount() }, 0);
        assert_eq!(*edits.lock().unwrap(), vec![(3, 1.0)]);

        assert!(drain_editor_edits(&edits, &input, &stash, None));
        assert_eq!(unsafe { input.getParameterCount() }, 1);
        assert_eq!(*stash.lock().unwrap(), vec![(3, 1.0)]);
    }

    use crate::plugin::{ParameterEdit, ParameterEditKind};

    fn control(controller: Option<ComPtr<IEditController>>) -> ControlShared {
        ControlShared {
            controller: Mutex::new(controller),
            deferred: Arc::new(ArrayQueue::new(4)),
            param_mirror: Arc::new(ParameterMirror::default()),
            is_processing: Arc::new(AtomicBool::new(false)),
            in_process_call: Arc::new(AtomicBool::new(false)),
            data_exchange: crate::internal::data_exchange::DataExchangeState::new(),
            dirty: Arc::new(AtomicBool::new(false)),
            notifications: Arc::new(Mutex::new(Vec::new())),
            spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
            units_stale: AtomicBool::new(false),
            component: Mutex::new(None),
            restart: Arc::new(AtomicI32::new(0)),
            lifecycle: AtomicI32::new(0),
            stale: AtomicU8::new(0),
            generation: AtomicU64::new(0),
            control_thread: thread::current().id(),
            editor: EditorShared::unattached(),
            class_uid: String::new(),
            single_component: false,
            call_gate: ControlCallGate::new(),
        }
    }

    /// A link with no controller, as the plugin's drop leaves it, applies nothing on any
    /// thread and keeps the parked values. Breaks by a service that takes values it cannot
    /// apply. The thread check needs a live controller, so a host pins it against a plugin.
    #[test]
    fn a_link_applies_nothing_off_the_control_thread_or_after_the_plugin() {
        let shared = control(None);
        shared.deferred.force_push((1, 0.5, 1));
        let off_thread = thread::scope(|s| s.spawn(|| shared.service()).join().unwrap());
        assert_eq!(off_thread, 0);
        assert_eq!(shared.service(), 0, "a dropped controller was called");
        assert_eq!(shared.deferred.len(), 1, "a parked value was consumed");
    }

    /// `ControlShared::service()` pumps foreground VST3 Data Exchange blocks on the control thread
    /// without holding the controller lock across receiver callbacks and without copying blocks
    /// into the diagnostic snapshot sink.
    #[test]
    fn a_link_services_foreground_data_exchange_without_holding_controller_lock() {
        struct ControllerAndReceiver {
            received: Arc<Mutex<Vec<Vec<u8>>>>,
            shared_ref: Arc<std::sync::OnceLock<std::sync::Weak<ControlShared>>>,
            lock_was_free: Arc<AtomicBool>,
        }

        impl vst3::Class for ControllerAndReceiver {
            type Interfaces = (IPluginBase, IEditController, IDataExchangeReceiver);
        }

        impl IPluginBaseTrait for ControllerAndReceiver {
            unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
                kResultOk
            }
            unsafe fn terminate(&self) -> tresult {
                kResultOk
            }
        }

        impl IEditControllerTrait for ControllerAndReceiver {
            unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getParameterCount(&self) -> int32 {
                0
            }
            unsafe fn getParameterInfo(&self, _index: int32, _info: *mut ParameterInfo) -> tresult {
                kInvalidArgument
            }
            unsafe fn getParamStringByValue(
                &self,
                _id: ParamID,
                _value: ParamValue,
                _string: *mut String128,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn getParamValueByString(
                &self,
                _id: ParamID,
                _string: *mut TChar,
                _value: *mut ParamValue,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn normalizedParamToPlain(&self, _id: ParamID, value: ParamValue) -> ParamValue {
                value
            }
            unsafe fn plainParamToNormalized(&self, _id: ParamID, value: ParamValue) -> ParamValue {
                value
            }
            unsafe fn getParamNormalized(&self, _id: ParamID) -> ParamValue {
                0.0
            }
            unsafe fn setParamNormalized(&self, _id: ParamID, _value: ParamValue) -> tresult {
                kResultOk
            }
            unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
                kResultOk
            }
            unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
                ptr::null_mut()
            }
        }

        impl IDataExchangeReceiverTrait for ControllerAndReceiver {
            unsafe fn queueOpened(
                &self,
                _user_context_id: DataExchangeUserContextID,
                _block_size: uint32,
                dispatch_on_background_thread: *mut TBool,
            ) {
                if !dispatch_on_background_thread.is_null() {
                    *dispatch_on_background_thread = 0;
                }
            }
            unsafe fn queueClosed(&self, _user_context_id: DataExchangeUserContextID) {}
            unsafe fn onDataExchangeBlocksReceived(
                &self,
                _user_context_id: DataExchangeUserContextID,
                num_blocks: uint32,
                blocks: *mut vst3::Steinberg::Vst::DataExchangeBlock,
                on_background_thread: TBool,
            ) {
                assert_eq!(on_background_thread, 0);
                let free = self
                    .shared_ref
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|shared| shared.controller.try_lock().is_ok());
                self.lock_was_free.store(free, Ordering::Release);
                let slice = std::slice::from_raw_parts(blocks, num_blocks as usize);
                for block in slice {
                    let data =
                        std::slice::from_raw_parts(block.data.cast::<u8>(), block.size as usize)
                            .to_vec();
                    self.received.lock().unwrap().push(data);
                }
            }
        }

        let received = Arc::new(Mutex::new(Vec::new()));
        let lock_was_free = Arc::new(AtomicBool::new(false));
        let shared_ref = Arc::new(std::sync::OnceLock::new());
        let mock = ComWrapper::new(ControllerAndReceiver {
            received: Arc::clone(&received),
            shared_ref: Arc::clone(&shared_ref),
            lock_was_free: Arc::clone(&lock_was_free),
        });
        let controller = mock.to_com_ptr::<IEditController>();
        let receiver = mock.to_com_ptr::<IDataExchangeReceiver>();

        let shared = Arc::new(control(controller));
        let _ = shared_ref.set(Arc::downgrade(&shared));
        let proc_ptr = ptr::NonNull::<IAudioProcessor>::dangling().as_ptr();
        shared.data_exchange.configure(proc_ptr, receiver);

        let mut qid = InvalidDataExchangeQueueID;
        assert_eq!(
            unsafe {
                shared
                    .data_exchange
                    .open_queue(proc_ptr, 8, 2, 8, 99, &mut qid)
            },
            kResultTrue
        );
        shared.data_exchange.set_active(true);
        shared.data_exchange.enter_process();
        let mut raw = vst3::Steinberg::Vst::DataExchangeBlock {
            data: ptr::null_mut(),
            size: 0,
            blockID: InvalidDataExchangeBlockID,
        };
        assert_eq!(
            unsafe { shared.data_exchange.lock_block(qid, &mut raw) },
            kResultTrue
        );
        unsafe {
            ptr::copy_nonoverlapping(b"LINKDATA".as_ptr(), raw.data.cast::<u8>(), 8);
        }
        assert_eq!(
            shared.data_exchange.free_block(qid, raw.blockID, true),
            kResultTrue
        );
        shared.data_exchange.leave_process();

        // Service via ControlShared: deferred param count is 0, foreground block is delivered,
        // and no diagnostic snapshot was copied.
        assert_eq!(shared.service(), 0);
        assert!(lock_was_free.load(Ordering::Acquire));
        assert_eq!(*received.lock().unwrap(), vec![b"LINKDATA".to_vec()]);
        assert!(shared.data_exchange.take_blocks().is_empty());

        shared.data_exchange.shutdown();
    }

    /// The dirty flag is taken once per raise. Breaks by a take that does not clear it.
    #[test]
    fn a_links_dirty_flag_is_taken_once() {
        let shared = control(None);
        assert!(!shared.take_dirty());
        shared.dirty.store(true, Ordering::Release);
        assert!(shared.take_dirty());
        assert!(!shared.take_dirty());
    }

    /// A link's drain takes the handler's requests, `IProgress` ones among them, in order, so
    /// a plugin the full queue refused is heard again, and a request that invalidates the
    /// unit cache leaves the mark for the `Plugin`, once, and the program-change table stale for
    /// a link's rebuild. Breaks by a drain that leaves the queue full or forgets a mark.
    #[test]
    fn a_links_drain_frees_the_queue_and_marks_the_units_stale_once() {
        use crate::internal::com_implementations::MAX_HOST_NOTIFICATIONS;
        use crate::plugin::HostNotification;

        let handler = ComWrapper::new(ComponentHandler::new(Arc::new(Mutex::new(Vec::new()))));
        let shared = ControlShared {
            notifications: handler.notification_queue(),
            ..control(None)
        };
        let progress = handler
            .to_com_ptr::<IComponentHandler>()
            .unwrap()
            .cast::<IProgress>()
            .expect("SDK query path");
        let mut id = 0;
        unsafe {
            for _ in 1..MAX_HOST_NOTIFICATIONS {
                assert_eq!(handler.setDirty(1), kResultOk);
            }
            assert_eq!(
                progress.start(
                    IProgress_::ProgressType_::UIBackgroundTask,
                    ptr::null(),
                    &mut id
                ),
                kResultOk
            );
            assert_eq!(handler.setDirty(1), kResultFalse, "the queue is full");
        }
        let taken = shared.take_host_notifications();
        assert_eq!(taken.len(), MAX_HOST_NOTIFICATIONS);
        assert!(matches!(
            taken.last(),
            Some(HostNotification::ProgressStarted { .. })
        ));
        assert!(!shared.units_stale(), "no request invalidated the units");
        assert!(!shared.take_stale().program_change);

        unsafe {
            assert_eq!(handler.setDirty(1), kResultOk, "the drained queue takes it");
            assert_eq!(handler.notifyProgramListChange(1, -1), kResultOk);
        }
        assert_eq!(shared.take_host_notifications().len(), 2);
        assert!(shared.units_stale());
        assert!(
            shared.take_stale().program_change,
            "the drain left the program-change table stale for a link's rebuild"
        );
        assert!(shared.take_units_stale());
        assert!(!shared.take_units_stale(), "the mark is taken once");
    }

    /// A link's drain holds the queue's lock only to swap the queue for its spare, so a plugin
    /// pushing from `process` while the drain collects finds the lock free, and its push lands
    /// in a queue as large as the cap and is drained next time. Breaks by a drain that collects
    /// the queue under its lock, that never swaps, or whose spare is not preallocated (the
    /// plugin's next push would reallocate).
    #[test]
    fn a_links_drain_collects_with_the_queue_unlocked() {
        use crate::plugin::HostNotification;

        let handler = ComWrapper::new(ComponentHandler::new(Arc::new(Mutex::new(Vec::new()))));
        let shared = ControlShared {
            notifications: handler.notification_queue(),
            ..control(None)
        };
        unsafe { assert_eq!(handler.setDirty(1), kResultOk) };
        let mut waited = None;
        let taken = shared.take_host_notifications_probed(|| {
            waited = Some(shared.notifications.try_lock().is_err());
            if waited == Some(false) {
                // The push a plugin's `process` makes while the drain collects.
                unsafe { assert_eq!(handler.setDirty(0), kResultOk) };
            }
        });
        assert_eq!(waited, Some(false), "a push met a held queue lock");
        assert!(matches!(
            taken.as_slice(),
            [HostNotification::DirtyChanged(true)]
        ));
        assert!(shared.notifications.lock().unwrap().capacity() >= MAX_HOST_NOTIFICATIONS);
        assert!(matches!(
            shared.take_host_notifications().as_slice(),
            [HostNotification::DirtyChanged(false)]
        ));
    }

    type Heard = Vec<(i32, ParameterEdit)>;

    /// A handler whose editor began a gesture on parameter 7 and set it to 0.25, as
    /// `performEdit` leaves it: the value in the value list, the gestures in the log.
    fn handler_with_a_gesture() -> ComponentHandler {
        let handler = ComponentHandler::new(Arc::new(Mutex::new(Vec::with_capacity(
            MAX_EDITOR_FEEDBACK,
        ))));
        unsafe {
            handler.beginEdit(7);
            handler.performEdit(7, 0.25);
        }
        handler
    }

    fn begin(id: u32) -> ParameterEdit {
        ParameterEdit {
            id,
            kind: ParameterEditKind::BeginGesture,
            value: None,
        }
    }

    fn value(id: u32, value: f64) -> ParameterEdit {
        ParameterEdit {
            id,
            kind: ParameterEditKind::ValueChange,
            value: Some(value),
        }
    }

    /// One capturing drain at chunk frame `offset`, as `process_chunk` makes it.
    fn capture(
        handler: &ComponentHandler,
        input: &ParameterChanges,
        stash: &Edits,
        heard: &mut Heard,
        offset: i32,
    ) -> bool {
        let heard = HeardEdits {
            handler,
            heard,
            offset,
        };
        drain_editor_edits(&handler.parameter_changes, input, stash, Some(heard))
    }

    /// Runs `f` while another thread holds `held`, or fails after ten seconds: `f` waiting on
    /// the lock fails rather than hangs.
    fn while_held<T: Send, R: Send>(held: &Mutex<T>, f: impl FnOnce() -> R + Send) -> R {
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(move || {
                let _guard = held.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.recv().unwrap();
            s.spawn(move || done_tx.send(f()).unwrap());
            let answer = done_rx.recv_timeout(Duration::from_secs(10));
            release_tx.send(()).unwrap();
            answer.expect("the drain waited on a held lock")
        })
    }

    /// A capturing drain hands the gestures over with their values, each at the chunk's frame
    /// in the caller's block, and empties the log, so `take_parameter_edits` finds nothing.
    /// Breaks by a capture that stamps offset 0, or leaves the log full.
    #[test]
    fn a_gesture_is_heard_with_its_value_at_the_chunks_frame() {
        let handler = handler_with_a_gesture();
        let (_, input, stash) = lists(Vec::new());
        let mut heard = Vec::with_capacity(8);
        assert!(capture(&handler, &input, &stash, &mut heard, 128));
        assert_eq!(unsafe { input.getParameterCount() }, 1);
        assert_eq!(heard, vec![(128, begin(7)), (128, value(7, 0.25))]);
        assert!(handler.take_parameter_edits().is_empty());
        assert_eq!(handler.edit_refusals(), 0);
    }

    /// A value the processor did not get this chunk keeps its gesture in the log, so no
    /// gesture is ever placed before the block that heard its value. Breaks by capturing
    /// whether or not the values were delivered.
    #[test]
    fn a_gesture_waits_while_its_value_waits() {
        let handler = handler_with_a_gesture();
        let (_, input, stash) = lists(Vec::new());
        let mut heard = Vec::with_capacity(8);
        let delivered = while_held(&stash, || capture(&handler, &input, &stash, &mut heard, 0));
        assert!(!delivered);
        assert_eq!(unsafe { input.getParameterCount() }, 0);
        assert!(heard.is_empty(), "a gesture went ahead of its value");
        assert_eq!(handler.edit_log().lock().unwrap().len(), 2);

        assert!(capture(&handler, &input, &stash, &mut heard, 0));
        assert_eq!(heard, vec![(0, begin(7)), (0, value(7, 0.25))]);
    }

    /// The audio thread never waits on the log: while `performEdit` holds it the values go
    /// ahead and the gestures wait for the next chunk, which places them late, never early.
    /// Breaks by taking the log with a blocking lock (the drain then waits past its deadline).
    #[test]
    fn a_held_log_is_left_for_the_next_chunk() {
        let handler = handler_with_a_gesture();
        let (_, input, stash) = lists(Vec::new());
        let mut heard = Vec::with_capacity(8);
        let delivered = while_held(handler.edit_log(), || {
            capture(&handler, &input, &stash, &mut heard, 0)
        });
        assert!(delivered, "the values wait for nothing the log holds");
        assert_eq!(unsafe { input.getParameterCount() }, 1);
        assert!(heard.is_empty());

        assert!(capture(&handler, &input, &stash, &mut heard, 64));
        assert_eq!(heard, vec![(64, begin(7)), (64, value(7, 0.25))]);
    }

    /// The buffer never grows on the audio thread: a gesture past its reserve is dropped and
    /// counted with the log's own refusals. Breaks by pushing past the capacity (the capacity
    /// assertion), or by dropping without counting.
    #[test]
    fn a_gesture_past_the_buffer_is_dropped_and_counted() {
        let handler = handler_with_a_gesture();
        unsafe { handler.endEdit(7) };
        let (_, input, stash) = lists(Vec::new());
        let mut heard = Vec::with_capacity(1);
        assert!(capture(&handler, &input, &stash, &mut heard, 0));
        assert_eq!(heard, vec![(0, begin(7))]);
        assert_eq!(heard.capacity(), 1);
        assert_eq!(handler.edit_refusals(), 2);
        assert!(handler.take_parameter_edits().is_empty());
    }
}

#[cfg(test)]
#[allow(clippy::unnecessary_cast)]
mod bus_activation_tests {
    use super::*;

    const MAIN: BusType = BusTypes_::kMain as BusType;
    const AUX: BusType = BusTypes_::kAux as BusType;
    const DEFAULT_ACTIVE: u32 = BusInfo_::BusFlags_::kDefaultActive as u32;

    /// Run the rule over one direction's buses, in index order.
    fn activation(buses: &[(BusType, u32)]) -> Vec<bool> {
        let mut main_seen = false;
        buses
            .iter()
            .map(|&(bus_type, flags)| activates_at_load(bus_type, flags, &mut main_seen))
            .collect()
    }

    /// TR5's layout: one stereo main bus with no flags. It must still start active.
    #[test]
    fn an_unflagged_main_bus_is_activated() {
        assert_eq!(activation(&[(MAIN, 0)]), [true]);
    }

    #[test]
    fn a_flagged_main_bus_is_activated() {
        assert_eq!(activation(&[(MAIN, DEFAULT_ACTIVE)]), [true]);
    }

    /// The `kDefaultActive` rule is kept for everything past the main bus: an unflagged
    /// sidechain stays off until the host asks for it.
    #[test]
    fn an_unflagged_aux_bus_stays_inactive() {
        assert_eq!(activation(&[(MAIN, 0), (AUX, 0)]), [true, false]);
    }

    #[test]
    fn a_flagged_aux_bus_is_activated() {
        assert_eq!(
            activation(&[(MAIN, 0), (AUX, DEFAULT_ACTIVE)]),
            [true, true]
        );
    }

    /// Only the first main bus is forced on; a further unflagged one is left to its flag.
    #[test]
    fn only_the_first_main_bus_is_forced() {
        assert_eq!(activation(&[(MAIN, 0), (MAIN, 0)]), [true, false]);
        assert_eq!(
            activation(&[(MAIN, 0), (MAIN, DEFAULT_ACTIVE)]),
            [true, true]
        );
    }

    /// The main bus need not sit at index 0.
    #[test]
    fn a_main_bus_after_an_aux_bus_is_still_forced() {
        assert_eq!(activation(&[(AUX, 0), (MAIN, 0)]), [false, true]);
    }
}

#[cfg(test)]
mod transport_midi_fixture_tests {
    use super::*;
    use crate::midi::PluginEventData;
    use crate::plugin::Plugin;
    use crate::transport::{TimeSignature, TransportCycle, TransportState, TransportValidity};
    use std::path::{Path, PathBuf};
    use vst3::{Class, ComRef};

    #[derive(Debug, Clone, PartialEq)]
    struct RecordedNoteEvent {
        is_note_on: bool,
        channel: i16,
        pitch: i16,
        velocity: f32,
        tuning: f32,
        note_id: i32,
        sample_offset: i32,
    }

    #[derive(Default)]
    struct RecorderState {
        contexts: Vec<ProcessContext>,
        events_per_block: Vec<Vec<RecordedNoteEvent>>,
        set_active_calls: Vec<bool>,
        set_processing_calls: Vec<bool>,
    }

    struct RecordingPlugin {
        recorder: Arc<Mutex<RecorderState>>,
        requirements: u32,
    }

    impl Class for RecordingPlugin {
        type Interfaces = (IComponent, IAudioProcessor, IProcessContextRequirements);
    }

    impl IPluginBaseTrait for RecordingPlugin {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    #[allow(clippy::unnecessary_cast)]
    impl IComponentTrait for RecordingPlugin {
        unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
            kResultFalse
        }
        unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
            kResultOk
        }
        unsafe fn getBusCount(&self, media_type: MediaType, dir: BusDirection) -> int32 {
            match (media_type as u32, dir as u32) {
                (t, d) if t == kAudio as u32 && d == kOutput as u32 => 1,
                (t, d) if t == kEvent as u32 && d == kInput as u32 => 1,
                _ => 0,
            }
        }
        unsafe fn getBusInfo(
            &self,
            media_type: MediaType,
            dir: BusDirection,
            index: int32,
            bus: *mut BusInfo,
        ) -> tresult {
            if bus.is_null() || index != 0 {
                return kInvalidArgument;
            }
            let info = &mut *bus;
            info.mediaType = media_type;
            info.direction = dir;
            info.busType = BusTypes_::kMain as BusType;
            info.flags = BusInfo_::BusFlags_::kDefaultActive as u32;
            info.channelCount =
                if media_type == kAudio as MediaType && dir == kOutput as BusDirection {
                    2
                } else {
                    16
                };
            kResultOk
        }
        unsafe fn getRoutingInfo(
            &self,
            _in_info: *mut RoutingInfo,
            _out_info: *mut RoutingInfo,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn activateBus(
            &self,
            _media_type: MediaType,
            _dir: BusDirection,
            _index: int32,
            _state: TBool,
        ) -> tresult {
            kResultOk
        }
        unsafe fn setActive(&self, state: TBool) -> tresult {
            self.recorder
                .lock()
                .unwrap()
                .set_active_calls
                .push(state != 0);
            kResultOk
        }
        unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
    }

    impl IAudioProcessorTrait for RecordingPlugin {
        unsafe fn setBusArrangements(
            &self,
            _inputs: *mut SpeakerArrangement,
            _num_ins: int32,
            _outputs: *mut SpeakerArrangement,
            _num_outs: int32,
        ) -> tresult {
            kResultOk
        }
        unsafe fn getBusArrangement(
            &self,
            dir: BusDirection,
            index: int32,
            arr: *mut SpeakerArrangement,
        ) -> tresult {
            if !arr.is_null() && dir == kOutput as BusDirection && index == 0 {
                *arr = 0b11; // stereo
                kResultOk
            } else {
                kResultFalse
            }
        }
        unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
            if symbolic_sample_size == SymbolicSampleSizes_::kSample32 as int32 {
                kResultTrue
            } else {
                kResultFalse
            }
        }
        unsafe fn getLatencySamples(&self) -> uint32 {
            0
        }
        unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
            kResultOk
        }
        unsafe fn setProcessing(&self, state: TBool) -> tresult {
            self.recorder
                .lock()
                .unwrap()
                .set_processing_calls
                .push(state != 0);
            kResultOk
        }
        unsafe fn process(&self, data: *mut ProcessData) -> tresult {
            let data = &*data;
            let mut rec = self.recorder.lock().unwrap();
            if !data.processContext.is_null() {
                rec.contexts.push(*data.processContext);
            }
            let mut block_events = Vec::new();
            if let Some(list) = ComRef::from_raw(data.inputEvents) {
                let count = list.getEventCount();
                for i in 0..count {
                    let mut ev: Event = std::mem::zeroed();
                    if list.getEvent(i, &mut ev) == kResultOk {
                        if ev.r#type == kNoteOnEvent as u16 {
                            let n = ev.__field0.noteOn;
                            block_events.push(RecordedNoteEvent {
                                is_note_on: true,
                                channel: n.channel,
                                pitch: n.pitch,
                                velocity: n.velocity,
                                tuning: n.tuning,
                                note_id: n.noteId,
                                sample_offset: ev.sampleOffset,
                            });
                        } else if ev.r#type == kNoteOffEvent as u16 {
                            let n = ev.__field0.noteOff;
                            block_events.push(RecordedNoteEvent {
                                is_note_on: false,
                                channel: n.channel,
                                pitch: n.pitch,
                                velocity: n.velocity,
                                tuning: n.tuning,
                                note_id: n.noteId,
                                sample_offset: ev.sampleOffset,
                            });
                        }
                    }
                }
            }
            rec.events_per_block.push(block_events);
            kResultOk
        }
        unsafe fn getTailSamples(&self) -> uint32 {
            0
        }
    }

    impl IProcessContextRequirementsTrait for RecordingPlugin {
        unsafe fn getProcessContextRequirements(&self) -> uint32 {
            self.requirements
        }
    }

    struct StubModule(PathBuf);
    impl VstModule for StubModule {
        fn get_factory(&self) -> Result<*mut IPluginFactory> {
            Err(Error::Other("stub module".into()))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    fn build_recording_plugin(
        sample_rate: f64,
        block_size: usize,
        requirements: u32,
    ) -> (Plugin, Arc<Mutex<RecorderState>>) {
        let recorder = Arc::new(Mutex::new(RecorderState::default()));
        let com_obj = ComWrapper::new(RecordingPlugin {
            recorder: Arc::clone(&recorder),
            requirements,
        });
        let component = com_obj.to_com_ptr::<IComponent>().expect("IComponent");
        let processor = com_obj
            .to_com_ptr::<IAudioProcessor>()
            .expect("IAudioProcessor");
        let host_app = create_host_application();
        #[cfg(target_os = "linux")]
        let run_loop = host_app.run_loop();
        let deferred_controller_sync = Arc::new(ArrayQueue::new(MAX_DEFERRED_CONTROLLER_SYNC));
        let info = PluginInfo {
            path: PathBuf::from("/fake/recording.vst3"),
            name: "RecordingFixture".into(),
            vendor: "Test".into(),
            version: "1.0".into(),
            category: "Instrument".into(),
            uid: "0123456789ABCDEF0123456789ABCDEF".into(),
            audio_inputs: 0,
            audio_outputs: 1,
            has_midi_input: true,
            has_midi_output: false,
            has_gui: false,
        };
        let control = Arc::new(ControlShared {
            controller: Mutex::new(None),
            deferred: Arc::clone(&deferred_controller_sync),
            param_mirror: Arc::new(ParameterMirror::default()),
            is_processing: Arc::new(AtomicBool::new(false)),
            in_process_call: Arc::new(AtomicBool::new(false)),
            data_exchange: host_app.data_exchange(),
            dirty: Arc::new(AtomicBool::new(false)),
            notifications: Arc::new(Mutex::new(Vec::new())),
            spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
            units_stale: AtomicBool::new(false),
            component: Mutex::new(Some(component.clone())),
            restart: Arc::new(AtomicI32::new(0)),
            lifecycle: AtomicI32::new(0),
            stale: AtomicU8::new(0),
            generation: AtomicU64::new(0),
            control_thread: thread::current().id(),
            editor: EditorShared::unattached(),
            class_uid: info.uid.clone(),
            single_component: true,
            call_gate: ControlCallGate::new(),
        });
        let internal = PluginImpl {
            component,
            processor,
            controller: None,
            single_component: true,
            info: info.clone(),
            compatibility: Vec::new(),
            transport: TransportState::default(),
            continuous_samples: 0,
            latency: 0,
            tail: 0,
            is_active: false,
            is_processing: false,
            sample_rate,
            block_size,
            applied_setup: None,
            process_mode: crate::plugin::ProcessMode::Realtime,
            process_context_requirements: normalize_process_context_requirements(requirements),
            prefetchable_support: None,
            sample_size: ProcessingSampleSize::F32,
            supports_f32: true,
            supports_f64: false,
            editor_probe_policy: EditorProbePolicy::ProbeOnLoad,
            bus_activation: BusActivationState {
                audio_inputs: Vec::new(),
                audio_outputs: vec![true],
                event_inputs: vec![true],
                event_outputs: Vec::new(),
            },
            note_tracker: NoteReleaseTracker::new(),
            midi_mapping_cache: MidiMappingCache::default(),
            program_change_cache: Vec::new(),
            live_controllers: ArrayQueue::new(16),
            cache_generations: CacheGenerations::default(),
            defer_cache_rebuilds: false,
            unit_cache: Mutex::new(None),
            process_data: None,
            component_handler: None,
            connection: None,
            pending_param_changes: Vec::with_capacity(MAX_PENDING_PARAM_CHANGES),
            dropped_param_changes: 0,
            gui_param_changes_for_host: Arc::new(Mutex::new(Vec::new())),
            heard_edits: Vec::new(),
            input_param_changes: ComWrapper::new(ParameterChanges::default()),
            output_param_changes: ComWrapper::new(ParameterChanges::default()),
            deferred_controller_sync,
            control: Arc::clone(&control),
            input_events: create_event_list(),
            output_events: create_event_list(),
            chunk_events: Vec::with_capacity(MAX_QUEUED_EVENTS),
            output_events_owned: Arc::new(ArrayQueue::new(16)),
            #[cfg(target_os = "linux")]
            run_loop,
            _factory: None,
            _module: Box::new(StubModule(PathBuf::from("/fake/recording.vst3"))),
            _host_app: host_app,
            control_thread: thread::current().id(),
        };
        let plugin = Plugin {
            info,
            compatibility: Vec::new(),
            is_processing: false,
            sample_rate,
            block_size,
            audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(2))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: Some(Box::new(internal)),
        };
        (plugin, recorder)
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn host_owned_process_context_chunk_splits_preroll_loop_wrap_and_monotonic_cont_time() {
        use ProcessContext_::StatesAndFlags_ as S;
        // 48 kHz, max block 512, 120 BPM => 24_000 samples per quarter note.
        let (mut plugin, recorder) = build_recording_plugin(48_000.0, 512, 0);
        plugin.start_processing().unwrap();

        // 1) Preroll with 7/32 time signature, recording + cycle active, bar position supplied.
        let state = TransportState::new()
            .with_playing(true)
            .with_recording(true)
            .with_cycle_active(true)
            .with_project_time_samples(-512)
            .with_project_time_music(Some(-512.0 / 24_000.0))
            .with_bar_position_music(Some(-0.875))
            .with_cycle(Some(TransportCycle::new(4.0, 8.0).unwrap()))
            .with_tempo(Some(120.0))
            .with_time_signature(Some(TimeSignature::new(7, 32).unwrap()));
        plugin.set_transport_state(state).unwrap();

        // Process a 1024-sample block (splits into two 512-sample chunks!).
        let mut big = AudioBuffers::new(0, 2, 1024, 48_000.0);
        plugin.process_audio(&mut big).unwrap();

        {
            let rec = recorder.lock().unwrap();
            assert_eq!(rec.contexts.len(), 2, "1024 frames split into 2x512 chunks");
            let c0 = rec.contexts[0];
            assert_eq!(c0.projectTimeSamples, -512);
            assert_eq!(c0.continousTimeSamples, 0);
            assert_eq!((c0.timeSigNumerator, c0.timeSigDenominator), (7, 32));
            assert!((c0.barPositionMusic - (-0.875)).abs() < 1e-12);
            assert_eq!((c0.cycleStartMusic, c0.cycleEndMusic), (4.0, 8.0));
            assert_ne!(c0.state & S::kPlaying as u32, 0);
            assert_ne!(c0.state & S::kRecording as u32, 0);
            assert_ne!(c0.state & S::kCycleActive as u32, 0);
            assert_ne!(c0.state & S::kBarPositionValid as u32, 0);
            assert_ne!(c0.state & S::kCycleValid as u32, 0);
            assert_ne!(c0.state & S::kTempoValid as u32, 0);
            assert_ne!(c0.state & S::kTimeSigValid as u32, 0);
            assert_ne!(c0.state & S::kContTimeValid as u32, 0);
            assert_ne!(c0.state & S::kProjectTimeMusicValid as u32, 0);

            let c1 = rec.contexts[1];
            assert_eq!(c1.projectTimeSamples, 0);
            assert_eq!(c1.continousTimeSamples, 512);
            assert!(c1.projectTimeMusic.abs() < 1e-12);
            assert!(
                c1.barPositionMusic.abs() < 1e-12,
                "crossing 0.0 from preroll advances bar start to 0.0, got {}",
                c1.barPositionMusic
            );
        }

        // 2) Loop wrap across [4.0, 8.0) in 4/4: start at 7.99 qn, advance 0.02133.. qn (512 samples).
        let loop_state = TransportState::new()
            .with_playing(true)
            .with_cycle_active(true)
            .with_project_time_samples(191_760)
            .with_project_time_music(Some(7.99))
            .with_bar_position_music(Some(4.0))
            .with_cycle(Some(TransportCycle::new(4.0, 8.0).unwrap()))
            .with_tempo(Some(120.0))
            .with_time_signature(Some(TimeSignature::new(4, 4).unwrap()));
        plugin.set_transport_state(loop_state).unwrap();
        let mut small = AudioBuffers::new(0, 2, 512, 48_000.0);
        plugin.process_audio(&mut small).unwrap();
        // Next block starts wrapped into [4.0, 8.0), while continuous time kept increasing!
        plugin.process_audio(&mut small).unwrap();

        {
            let rec = recorder.lock().unwrap();
            let pre_wrap = rec.contexts[2];
            let post_wrap = rec.contexts[3];
            assert_eq!(pre_wrap.continousTimeSamples, 1024);
            assert_eq!(post_wrap.continousTimeSamples, 1536);
            assert!(
                post_wrap.projectTimeMusic >= 4.0 && post_wrap.projectTimeMusic < 4.05,
                "projectTimeMusic must wrap into [4.0, 8.0), got {}",
                post_wrap.projectTimeMusic
            );
            assert!(
                post_wrap.projectTimeSamples < pre_wrap.projectTimeSamples,
                "projectTimeSamples wraps back with loop while continuous time increases"
            );
            assert_eq!(post_wrap.barPositionMusic, 4.0);
        }

        // 3) Reverse seek + stop + explicit validity suppression: continuous time still increases!
        let suppressed = TransportState::new()
            .with_playing(false)
            .with_project_time_samples(100)
            .with_project_time_music(Some(1.0))
            .with_bar_position_music(Some(0.0))
            .with_cycle(Some(TransportCycle::new(0.0, 4.0).unwrap()))
            .with_validity(TransportValidity {
                bar_position: false,
                cycle: false,
                ..TransportValidity::default()
            });
        plugin.set_transport_state(suppressed).unwrap();
        plugin.process_audio(&mut small).unwrap();
        plugin.process_audio(&mut small).unwrap();

        {
            let rec = recorder.lock().unwrap();
            let stopped0 = rec.contexts[4];
            let stopped1 = rec.contexts[5];
            assert_eq!(stopped0.state & S::kPlaying as u32, 0);
            assert_eq!(stopped0.state & S::kBarPositionValid as u32, 0);
            assert_eq!(stopped0.state & S::kCycleValid as u32, 0);
            assert_eq!(stopped0.projectTimeSamples, 100);
            assert_eq!(stopped1.projectTimeSamples, 100);
            assert_eq!(stopped0.continousTimeSamples, 2048);
            assert_eq!(stopped1.continousTimeSamples, 2560);
        }
        assert_eq!(plugin.continuous_time_samples().unwrap(), 3072);
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn tempo_change_and_unknown_tempo_keep_musical_position_consistent() {
        use ProcessContext_::StatesAndFlags_ as S;
        let (mut plugin, recorder) = build_recording_plugin(48_000.0, 480, 0);
        plugin.start_processing().unwrap();

        // Start at 3/4 bar origin 16.0 (e.g., meter change at bar 5) at 120 BPM.
        let state = TransportState::new()
            .with_playing(true)
            .with_project_time_samples(0)
            .with_project_time_music(Some(18.99))
            .with_bar_position_music(Some(16.0))
            .with_tempo(Some(120.0))
            .with_time_signature(Some(TimeSignature::new(3, 4).unwrap()));
        plugin.set_transport_state(state).unwrap();

        // 480 samples at 48kHz @ 120 BPM = 0.02 quarter notes -> crosses 19.0!
        let mut buf = AudioBuffers::new(0, 2, 480, 48_000.0);
        plugin.process_audio(&mut buf).unwrap();
        // Switch tempo to 60 BPM (0.01 qn per 480 samples).
        plugin.set_tempo(60.0).unwrap();
        plugin.process_audio(&mut buf).unwrap();
        // Switch to host-owned unknown tempo (tempo: None) — musical time must not fabricate progress.
        let mut no_tempo = plugin.transport_state().unwrap();
        no_tempo.tempo = None;
        plugin.set_transport_state(no_tempo).unwrap();
        plugin.process_audio(&mut buf).unwrap();
        plugin.process_audio(&mut buf).unwrap();

        let rec = recorder.lock().unwrap();
        assert_eq!(rec.contexts[0].barPositionMusic, 16.0);
        assert_eq!(
            rec.contexts[1].barPositionMusic, 19.0,
            "3/4 meter-change origin 16.0 advances to 19.0, not 18.0"
        );
        assert!((rec.contexts[1].projectTimeMusic - 19.01).abs() < 1e-9);
        assert!((rec.contexts[2].projectTimeMusic - 19.02).abs() < 1e-9);
        assert_eq!(rec.contexts[2].state & S::kTempoValid as u32, 0);
        assert!(
            (rec.contexts[3].projectTimeMusic - rec.contexts[2].projectTimeMusic).abs() < 1e-12,
            "without valid tempo, musical time must stay consistent rather than using a stale tempo"
        );
    }

    #[test]
    fn tuned_note_on_extremes_overlapping_voices_and_exact_release_obligations() {
        let (mut plugin, recorder) = build_recording_plugin(48_000.0, 512, 0);
        plugin.start_processing().unwrap();

        // Overlapping ordinary tuned notes on the same key + extremes.
        plugin
            .send_midi_note_tuned_at(60, 100, MidiChannel::Ch1, 37.5, 10)
            .unwrap();
        plugin
            .send_midi_note_tuned_at(60, 90, MidiChannel::Ch1, -12.25, 20)
            .unwrap();
        plugin
            .send_midi_note_tuned_at(
                61,
                80,
                MidiChannel::Ch1,
                crate::midi::MAX_NOTE_TUNING_CENTS,
                30,
            )
            .unwrap();
        plugin
            .send_midi_note_tuned_at(
                62,
                80,
                MidiChannel::Ch1,
                -crate::midi::MAX_NOTE_TUNING_CENTS,
                40,
            )
            .unwrap();
        // Overlapping per-voice NoteId tuned notes on the same key (Ch2, pitch 64).
        let id1 = plugin
            .note_on_tuned_at(MidiChannel::Ch2, 64, 110, 50.0, 4)
            .unwrap();
        let id2 = plugin
            .note_on_tuned_at(MidiChannel::Ch2, 64, 80, -25.0, 8)
            .unwrap();
        assert_ne!(id1, id2);

        let mut buf = AudioBuffers::new(0, 2, 512, 48_000.0);
        plugin.process_audio(&mut buf).unwrap();

        // Release id1 via note_off and one of the two overlapping ordinary pitch-60 notes via normal NoteOff.
        plugin.note_off_at(id1, 16).unwrap();
        plugin.send_midi_note_off(60, MidiChannel::Ch1).unwrap();
        plugin.process_audio(&mut buf).unwrap();

        // Panic must release id2 (with its exact -25.0 tuning!), the remaining ordinary pitch-60 note,
        // and the extreme notes 61 and 62 — without re-releasing id1 or double-releasing 60.
        plugin.midi_panic().unwrap();
        plugin.process_audio(&mut buf).unwrap();

        let rec = recorder.lock().unwrap();
        // Block 0: all 6 NoteOns with exact tuning, pitch, channel, noteId, offset.
        let b0 = &rec.events_per_block[0];
        assert_eq!(b0.len(), 6);
        assert!(
            b0[0].is_note_on
                && b0[0].pitch == 60
                && b0[0].tuning == 37.5
                && b0[0].note_id == -1
                && b0[0].sample_offset == 10
        );
        assert!(
            b0[1].is_note_on
                && b0[1].pitch == 60
                && b0[1].tuning == -12.25
                && b0[1].note_id == -1
                && b0[1].sample_offset == 20
        );
        assert!(b0[2].is_note_on && b0[2].pitch == 61 && b0[2].tuning == 12_000.0);
        assert!(b0[3].is_note_on && b0[3].pitch == 62 && b0[3].tuning == -12_000.0);
        assert!(
            b0[4].is_note_on
                && b0[4].channel == 1
                && b0[4].pitch == 64
                && b0[4].tuning == 50.0
                && b0[4].note_id == id1.raw()
        );
        assert!(
            b0[5].is_note_on
                && b0[5].channel == 1
                && b0[5].pitch == 64
                && b0[5].tuning == -25.0
                && b0[5].note_id == id2.raw()
        );

        // Block 1: exact release for id1 (preserving +50.0 tuning) and 1 ordinary release for pitch 60.
        let b1 = &rec.events_per_block[1];
        assert_eq!(b1.len(), 2);
        assert!(
            !b1[0].is_note_on
                && b1[0].note_id == id1.raw()
                && b1[0].channel == 1
                && b1[0].pitch == 64
                && b1[0].tuning == 50.0
                && b1[0].sample_offset == 16
        );
        assert!(
            !b1[1].is_note_on && b1[1].note_id == -1 && b1[1].channel == 0 && b1[1].pitch == 60
        );

        // Block 2: panic releases id2 (with -25.0 tuning), 1 remaining pitch-60, 1 pitch-61, 1 pitch-62.
        let b2 = &rec.events_per_block[2];
        assert_eq!(b2.len(), 4);
        assert!(
            !b2[0].is_note_on
                && b2[0].note_id == id2.raw()
                && b2[0].channel == 1
                && b2[0].pitch == 64
                && b2[0].tuning == -25.0
        );
        let ordinary_pitches: Vec<i16> = b2[1..]
            .iter()
            .map(|e| {
                assert!(!e.is_note_on && e.note_id == -1 && e.channel == 0);
                e.pitch
            })
            .collect();
        assert_eq!(ordinary_pitches, vec![60, 61, 62]);
    }

    #[test]
    fn tracker_rejects_saturation_before_mutation_and_preserves_fifo_panic_order() {
        let events = HostEventList::new();
        let mut tracker = NoteReleaseTracker::with_limits(2, 4);

        // 2 NoteId voices + 2 duplicate ordinary voices fills total_obligations to 4.
        let id1 = tracker
            .note_on_tuned(&events, MidiChannel::Ch1, 60, 100, 15.0, 0)
            .unwrap();
        let id2 = tracker
            .note_on_tuned(&events, MidiChannel::Ch1, 60, 100, -15.0, 0)
            .unwrap();
        let next_before_reject = tracker.next_note_id;
        // 3rd NoteId exceeds max_tracked_notes (2): rejected cleanly before mutating next_note_id.
        assert!(matches!(
            tracker.note_on_tuned(&events, MidiChannel::Ch1, 62, 100, 0.0, 0),
            Err(Error::MidiQueueFull)
        ));
        assert_eq!(tracker.next_note_id, next_before_reject);
        assert_eq!(tracker.active_notes.len(), 2);

        // 2 ordinary duplicate notes fill remaining 2 slots of max_release_obligations (4).
        tracker
            .send_ordinary_note_on(&events, MidiChannel::Ch2, 67, 100, 0.0, 0)
            .unwrap();
        tracker
            .send_ordinary_note_on(&events, MidiChannel::Ch2, 67, 100, 0.0, 0)
            .unwrap();
        // 5th total note rejected cleanly before mutation.
        assert!(matches!(
            tracker.send_ordinary_note_on(&events, MidiChannel::Ch2, 67, 100, 0.0, 0),
            Err(Error::MidiQueueFull)
        ));
        assert_eq!(tracker.ordinary_active_total, 2);

        // Now saturate HostEventList to MAX_QUEUED_EVENTS (4096).
        let mut filler = 4usize;
        while filler < MAX_QUEUED_EVENTS {
            assert!(events.add_event(PluginEvent {
                bus_index: 0,
                sample_offset: 0,
                ppq_position: 0.0,
                flags: 0,
                data: PluginEventData::PolyPressure {
                    channel: 0,
                    pitch: 60,
                    pressure: 0.5,
                    note_id: -1,
                },
            }));
            filler += 1;
        }
        // Release id1 while queue is full -> deferred into pending_releases without dropping.
        tracker.note_off(&events, id1, 0).unwrap();
        assert_eq!(tracker.pending_release_count(), 1);
        assert_eq!(tracker.active_notes.len(), 1);

        // Trigger panic while queue is full -> captures id2 and both duplicate pitch-67 voices in FIFO order.
        assert!(!tracker.enqueue_panic_releases(&events));
        assert_eq!(tracker.pending_release_count(), 4);
        assert_eq!(tracker.active_notes.len(), 0);
        assert_eq!(tracker.ordinary_active_total, 0);

        // Retrying panic while still full is idempotent (no duplicate releases queued).
        assert!(!tracker.enqueue_panic_releases(&events));
        assert_eq!(tracker.pending_release_count(), 4);

        // Starting a new note while deferred releases are pending is rejected cleanly.
        assert!(matches!(
            tracker.send_ordinary_note_on(&events, MidiChannel::Ch1, 72, 100, 0.0, 0),
            Err(Error::MidiQueueFull)
        ));

        // Drain the saturated event list (simulating a processed block) and flush.
        events.clear();
        assert!(tracker.flush_releases(&events));
        assert_eq!(tracker.pending_release_count(), 0);

        let mut drained = Vec::new();
        events.drain_each(|ev| drained.push(ev));
        assert_eq!(drained.len(), 4);
        // Exact FIFO order: id1 (from note_off), id2 (from panic), then 2x ordinary (Ch2, 67).
        assert!(matches!(
            drained[0].data,
            PluginEventData::NoteOff { note_id, pitch: 60, tuning, .. }
                if note_id == id1.raw() && tuning == 15.0
        ));
        assert!(matches!(
            drained[1].data,
            PluginEventData::NoteOff { note_id, pitch: 60, tuning, .. }
                if note_id == id2.raw() && tuning == -15.0
        ));
        assert!(matches!(
            drained[2].data,
            PluginEventData::NoteOff {
                note_id: -1,
                channel: 1,
                pitch: 67,
                ..
            }
        ));
        assert!(matches!(
            drained[3].data,
            PluginEventData::NoteOff {
                note_id: -1,
                channel: 1,
                pitch: 67,
                ..
            }
        ));
    }

    #[test]
    fn full_queue_panic_drains_automatically_across_blocks_and_reset_avoids_set_active() {
        let (mut plugin, recorder) = build_recording_plugin(48_000.0, 512, 0);
        plugin.start_processing().unwrap();

        // Start overlapping ordinary voices + a tuned NoteId voice.
        plugin.send_midi_note(60, 100, MidiChannel::Ch1).unwrap();
        plugin.send_midi_note(60, 100, MidiChannel::Ch1).unwrap();
        let id = plugin
            .note_on_tuned(MidiChannel::Ch1, 64, 100, 22.5)
            .unwrap();

        // Saturate the remaining input event list slots with PolyAftertouch.
        for _ in 3..MAX_QUEUED_EVENTS {
            plugin
                .send_midi_event(MidiEvent::PolyAftertouch {
                    channel: MidiChannel::Ch1,
                    note: 60,
                    pressure: 64,
                })
                .unwrap();
        }
        // Further note-on fails cleanly with MidiQueueFull.
        assert!(matches!(
            plugin.send_midi_note(72, 100, MidiChannel::Ch1),
            Err(Error::MidiQueueFull)
        ));
        // Panic while saturated defers all 3 releases and reports MidiQueueFull.
        assert!(matches!(plugin.midi_panic(), Err(Error::MidiQueueFull)));
        assert_eq!(plugin.pending_note_releases(), 3);
        // Retry while still saturated does not duplicate releases.
        assert!(matches!(plugin.midi_panic(), Err(Error::MidiQueueFull)));
        assert_eq!(plugin.pending_note_releases(), 3);

        // Processing block 1 drains the 4096 events and automatically flushes the 3 deferred releases.
        let mut buf = AudioBuffers::new(0, 2, 512, 48_000.0);
        plugin.process_audio(&mut buf).unwrap();
        assert_eq!(plugin.pending_note_releases(), 0);
        // Panic retry now succeeds immediately.
        plugin.midi_panic().unwrap();
        // Block 2 delivers the 3 deferred releases in FIFO order (id first, then 2x pitch 60).
        plugin.process_audio(&mut buf).unwrap();

        {
            let rec = recorder.lock().unwrap();
            let b1 = &rec.events_per_block[1];
            assert_eq!(b1.len(), 3);
            assert!(
                !b1[0].is_note_on
                    && b1[0].note_id == id.raw()
                    && b1[0].pitch == 64
                    && b1[0].tuning == 22.5
            );
            assert!(!b1[1].is_note_on && b1[1].note_id == -1 && b1[1].pitch == 60);
            assert!(!b1[2].is_note_on && b1[2].note_id == -1 && b1[2].pitch == 60);
        }

        // Now test reset_processing(): calls setProcessing(0) -> setProcessing(1) WITHOUT setActive,
        // and clears active notes & stale queued events.
        let active_calls_before = recorder.lock().unwrap().set_active_calls.len();
        plugin.send_midi_note(65, 100, MidiChannel::Ch1).unwrap();
        plugin.reset_processing().unwrap();
        assert!(plugin.is_processing());
        {
            let rec = recorder.lock().unwrap();
            assert_eq!(
                rec.set_active_calls.len(),
                active_calls_before,
                "reset_processing must not invoke control-thread-only IComponent::setActive"
            );
            let len = rec.set_processing_calls.len();
            assert!(len >= 3);
            assert!(!rec.set_processing_calls[len - 2]);
            assert!(rec.set_processing_calls[len - 1]);
        }
        // Processing a block after reset sees no stale note-on, and panic emits 0 note-offs.
        plugin.process_audio(&mut buf).unwrap();
        plugin.midi_panic().unwrap();
        plugin.process_audio(&mut buf).unwrap();
        {
            let rec = recorder.lock().unwrap();
            let n = rec.events_per_block.len();
            assert!(rec.events_per_block[n - 2].is_empty());
            assert!(rec.events_per_block[n - 1].is_empty());
        }

        // Stop/start processing also clears ordinary note counts so restart never leaks stale releases.
        plugin.send_midi_note(69, 100, MidiChannel::Ch1).unwrap();
        plugin.stop_processing().unwrap();
        plugin.start_processing().unwrap();
        plugin.midi_panic().unwrap();
        plugin.process_audio(&mut buf).unwrap();
        assert!(recorder
            .lock()
            .unwrap()
            .events_per_block
            .last()
            .unwrap()
            .is_empty());
    }

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn realtime_runner_applies_full_transport_state_tuned_notes_panic_and_reset() {
        use ProcessContext_::StatesAndFlags_ as S;
        let (plugin, recorder) = build_recording_plugin(48_000.0, 512, 0);
        let (mut runner, mut control) = crate::realtime::RealtimePluginRunner::new(plugin, 64);
        runner.start().unwrap();

        let state = TransportState::new()
            .with_playing(true)
            .with_recording(true)
            .with_cycle_active(true)
            .with_project_time_samples(-256)
            .with_project_time_music(Some(-0.25))
            .with_bar_position_music(Some(-4.0))
            .with_cycle(Some(TransportCycle::new(0.0, 8.0).unwrap()))
            .with_tempo(Some(140.0))
            .with_time_signature(Some(TimeSignature::new(5, 32).unwrap()));
        assert!(control.set_transport_state(state));
        assert!(control.send_midi_note_tuned_at(60, 100, MidiChannel::Ch1, 42.5, 12));

        let mut buf = AudioBuffers::new(0, 2, 512, 48_000.0);
        runner.process(&mut buf).unwrap();

        assert!(control.midi_panic());
        runner.process(&mut buf).unwrap();

        assert!(control.reset_processing());
        runner.process(&mut buf).unwrap();

        {
            let rec = recorder.lock().unwrap();
            let c0 = rec.contexts[0];
            assert_eq!(c0.projectTimeSamples, -256);
            assert_eq!(c0.tempo, 140.0);
            assert_eq!((c0.timeSigNumerator, c0.timeSigDenominator), (5, 32));
            assert_ne!(c0.state & S::kRecording as u32, 0);
            assert_ne!(c0.state & S::kCycleActive as u32, 0);
            assert_ne!(c0.state & S::kBarPositionValid as u32, 0);
            assert_ne!(c0.state & S::kCycleValid as u32, 0);

            assert_eq!(rec.events_per_block[0].len(), 1);
            assert!(
                rec.events_per_block[0][0].is_note_on
                    && rec.events_per_block[0][0].pitch == 60
                    && rec.events_per_block[0][0].tuning == 42.5
                    && rec.events_per_block[0][0].sample_offset == 12
            );
            assert_eq!(rec.events_per_block[1].len(), 1);
            assert!(
                !rec.events_per_block[1][0].is_note_on && rec.events_per_block[1][0].pitch == 60
            );
            assert!(rec.events_per_block[2].is_empty());
        }

        runner.stop().unwrap();
        drop(runner);
        assert!(control.service_teardown());
    }

    #[derive(Default)]
    struct ParamControlFixtureState {
        values: std::collections::HashMap<u32, f64>,
        controller_set_calls: Vec<(u32, f64, ThreadId)>,
        component_state: Vec<u8>,
        controller_state: Vec<u8>,
        component_get_state_calls: usize,
        controller_get_state_calls: usize,
        component_set_state_calls: usize,
        controller_set_component_state_calls: usize,
        controller_set_state_calls: usize,
        input_points_per_block: Vec<Vec<(u32, i32, f64)>>,
        scripted_output_points: Vec<(u32, i32, f64)>,
    }

    fn write_string128(dest: &mut String128, text: &str) {
        dest.fill(0);
        for (slot, unit) in dest.iter_mut().take(127).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    unsafe fn read_utf16_ptr(ptr: *const TChar) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut units = Vec::new();
        let mut i = 0usize;
        while i < 1024 {
            let ch = *ptr.add(i);
            if ch == 0 {
                break;
            }
            units.push(ch);
            i += 1;
        }
        String::from_utf16_lossy(&units)
    }

    unsafe fn write_ibstream(stream: *mut IBStream, bytes: &[u8]) -> tresult {
        if stream.is_null() {
            return kInvalidArgument;
        }
        let Some(stream_ref) = ComRef::<IBStream>::from_raw(stream) else {
            return kInvalidArgument;
        };
        let mut written: int32 = 0;
        stream_ref.write(
            bytes.as_ptr() as *mut std::ffi::c_void,
            bytes.len() as int32,
            &mut written,
        )
    }

    unsafe fn read_ibstream(stream: *mut IBStream) -> Vec<u8> {
        let Some(stream_ref) = ComRef::<IBStream>::from_raw(stream) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let mut read: int32 = 0;
            let res = stream_ref.read(
                buf.as_mut_ptr() as *mut std::ffi::c_void,
                buf.len() as int32,
                &mut read,
            );
            if res != kResultOk || read <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..read as usize]);
        }
        out
    }

    struct SplitProcessorFixture {
        state: Arc<Mutex<ParamControlFixtureState>>,
    }

    impl vst3::Class for SplitProcessorFixture {
        type Interfaces = (IPluginBase, IComponent, IAudioProcessor);
    }

    impl IPluginBaseTrait for SplitProcessorFixture {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    impl IComponentTrait for SplitProcessorFixture {
        unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
            kNotImplemented
        }
        unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
            kResultOk
        }
        #[allow(clippy::unnecessary_cast)]
        unsafe fn getBusCount(&self, media_type: MediaType, dir: BusDirection) -> int32 {
            let m = media_type as u32;
            let d = dir as u32;
            if (m == kAudio as u32 && d == kOutput as u32)
                || (m == kEvent as u32 && d == kInput as u32)
            {
                1
            } else {
                0
            }
        }
        #[allow(clippy::unnecessary_cast)]
        unsafe fn getBusInfo(
            &self,
            media_type: MediaType,
            dir: BusDirection,
            index: int32,
            bus: *mut BusInfo,
        ) -> tresult {
            if index != 0 {
                return kInvalidArgument;
            }
            let b = &mut *bus;
            b.mediaType = media_type;
            b.direction = dir;
            b.channelCount = if media_type as u32 == kAudio as u32 {
                2
            } else {
                1
            };
            b.busType = BusTypes_::kMain as i32;
            b.flags = BusInfo_::BusFlags_::kDefaultActive as u32;
            kResultOk
        }
        unsafe fn getRoutingInfo(
            &self,
            _in_info: *mut RoutingInfo,
            _out_info: *mut RoutingInfo,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn activateBus(
            &self,
            _t: MediaType,
            _d: BusDirection,
            _i: int32,
            _s: TBool,
        ) -> tresult {
            kResultOk
        }
        unsafe fn setActive(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, state: *mut IBStream) -> tresult {
            let bytes = read_ibstream(state);
            let mut s = self.state.lock().unwrap();
            s.component_state = bytes;
            s.component_set_state_calls += 1;
            kResultOk
        }
        unsafe fn getState(&self, state: *mut IBStream) -> tresult {
            let bytes = {
                let mut s = self.state.lock().unwrap();
                s.component_get_state_calls += 1;
                s.component_state.clone()
            };
            write_ibstream(state, &bytes)
        }
    }

    impl IAudioProcessorTrait for SplitProcessorFixture {
        unsafe fn setBusArrangements(
            &self,
            _inputs: *mut SpeakerArrangement,
            _num_ins: int32,
            _outputs: *mut SpeakerArrangement,
            _num_outs: int32,
        ) -> tresult {
            kResultOk
        }
        #[allow(clippy::unnecessary_cast)]
        unsafe fn getBusArrangement(
            &self,
            dir: BusDirection,
            index: int32,
            arr: *mut SpeakerArrangement,
        ) -> tresult {
            if dir as u32 == kOutput as u32 && index == 0 {
                *arr = 3; // stereo
                kResultOk
            } else {
                kInvalidArgument
            }
        }
        unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
            if symbolic_sample_size == SymbolicSampleSizes_::kSample32 as i32 {
                kResultOk
            } else {
                kResultFalse
            }
        }
        unsafe fn getLatencySamples(&self) -> uint32 {
            0
        }
        unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
            kResultOk
        }
        unsafe fn setProcessing(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn process(&self, data: *mut ProcessData) -> tresult {
            let data = &*data;
            let mut received = Vec::new();
            if let Some(inputs) = ComRef::<IParameterChanges>::from_raw(data.inputParameterChanges)
            {
                let count = inputs.getParameterCount();
                for q_idx in 0..count {
                    if let Some(q) =
                        ComRef::<IParamValueQueue>::from_raw(inputs.getParameterData(q_idx))
                    {
                        let id = q.getParameterId();
                        let pcount = q.getPointCount();
                        for p_idx in 0..pcount {
                            let mut offset = 0;
                            let mut val = 0.0;
                            if q.getPoint(p_idx, &mut offset, &mut val) == kResultOk {
                                received.push((id, offset, val));
                            }
                        }
                    }
                }
            }
            let scripted = {
                let mut s = self.state.lock().unwrap();
                s.input_points_per_block.push(received);
                std::mem::take(&mut s.scripted_output_points)
            };
            if let Some(outputs) =
                ComRef::<IParameterChanges>::from_raw(data.outputParameterChanges)
            {
                for (id, offset, value) in scripted {
                    let mut q_idx = -1;
                    let q_ptr = outputs.addParameterData(&id, &mut q_idx);
                    if let Some(q) = ComRef::<IParamValueQueue>::from_raw(q_ptr) {
                        let mut p_idx = -1;
                        let _ = q.addPoint(offset, value, &mut p_idx);
                    }
                }
            }
            kResultOk
        }
        unsafe fn getTailSamples(&self) -> uint32 {
            0
        }
    }

    struct SplitControllerFixture {
        state: Arc<Mutex<ParamControlFixtureState>>,
    }

    impl vst3::Class for SplitControllerFixture {
        type Interfaces = (IPluginBase, IEditController);
    }

    impl IPluginBaseTrait for SplitControllerFixture {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    impl IEditControllerTrait for SplitControllerFixture {
        unsafe fn setComponentState(&self, state: *mut IBStream) -> tresult {
            let bytes = read_ibstream(state);
            let mut s = self.state.lock().unwrap();
            s.controller_set_component_state_calls += 1;
            // Sync param 1 from component state byte 0 if present (0..=100 -> 0.0..=1.0).
            if let Some(&b) = bytes.first() {
                s.values.insert(1, f64::from(b.min(100)) / 100.0);
            }
            kResultOk
        }
        unsafe fn setState(&self, state: *mut IBStream) -> tresult {
            let bytes = read_ibstream(state);
            let mut s = self.state.lock().unwrap();
            s.controller_state = bytes;
            s.controller_set_state_calls += 1;
            kResultOk
        }
        unsafe fn getState(&self, state: *mut IBStream) -> tresult {
            let bytes = {
                let mut s = self.state.lock().unwrap();
                s.controller_get_state_calls += 1;
                s.controller_state.clone()
            };
            write_ibstream(state, &bytes)
        }
        unsafe fn getParameterCount(&self) -> int32 {
            4
        }
        unsafe fn getParameterInfo(&self, index: int32, info: *mut ParameterInfo) -> tresult {
            let info = &mut *info;
            *info = std::mem::zeroed();
            match index {
                0 => {
                    info.id = 1;
                    write_string128(&mut info.title, "Gain");
                    write_string128(&mut info.units, "%");
                    info.stepCount = 0;
                    info.defaultNormalizedValue = 0.5;
                    info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate;
                }
                1 => {
                    info.id = 2;
                    write_string128(&mut info.title, "Octave");
                    info.stepCount = 4;
                    info.defaultNormalizedValue = 0.5;
                    info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate;
                }
                2 => {
                    info.id = 3;
                    write_string128(&mut info.title, "Waveform");
                    info.stepCount = 2;
                    info.defaultNormalizedValue = 0.0;
                    info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate
                        | ParameterInfo_::ParameterFlags_::kIsList;
                }
                3 => {
                    info.id = 100;
                    write_string128(&mut info.title, "GainReduction");
                    write_string128(&mut info.units, "dB");
                    info.stepCount = 0;
                    info.defaultNormalizedValue = 0.0;
                    info.flags = ParameterInfo_::ParameterFlags_::kIsReadOnly;
                }
                _ => return kInvalidArgument,
            }
            kResultOk
        }
        unsafe fn getParamStringByValue(
            &self,
            id: ParamID,
            value: ParamValue,
            string: *mut String128,
        ) -> tresult {
            let formatted = match id {
                1 => format!("{:.1}%", value * 100.0),
                2 => format!("Oct {}", (value * 4.0).round() as i32),
                3 => match (value * 2.0).round() as i32 {
                    0 => "Sine".to_string(),
                    1 => "Saw".to_string(),
                    _ => "Square".to_string(),
                },
                100 => format!("-{:.1} dB", value * 24.0),
                _ => return kInvalidArgument,
            };
            write_string128(&mut *string, &formatted);
            kResultOk
        }
        unsafe fn getParamValueByString(
            &self,
            id: ParamID,
            string: *mut TChar,
            value: *mut ParamValue,
        ) -> tresult {
            let text = read_utf16_ptr(string);
            if text == "out-of-range" {
                *value = 1.5;
                return kResultOk;
            }
            if text == "nan" {
                *value = f64::NAN;
                return kResultOk;
            }
            let parsed = match id {
                1 => text
                    .trim()
                    .strip_suffix('%')
                    .unwrap_or(text.trim())
                    .parse::<f64>()
                    .ok()
                    .map(|pct| pct / 100.0),
                3 => match text.trim() {
                    "Sine" => Some(0.0),
                    "Saw" => Some(0.5),
                    "Square" => Some(1.0),
                    _ => None,
                },
                _ => None,
            };
            match parsed {
                Some(v) => {
                    *value = v;
                    kResultOk
                }
                None => kResultFalse,
            }
        }
        unsafe fn normalizedParamToPlain(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn plainParamToNormalized(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn getParamNormalized(&self, id: ParamID) -> ParamValue {
            self.state
                .lock()
                .unwrap()
                .values
                .get(&id)
                .copied()
                .unwrap_or(0.0)
        }
        unsafe fn setParamNormalized(&self, id: ParamID, value: ParamValue) -> tresult {
            let mut s = self.state.lock().unwrap();
            s.values.insert(id, value);
            s.controller_set_calls
                .push((id, value, thread::current().id()));
            kResultOk
        }
        unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
            kResultOk
        }
        unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
            ptr::null_mut()
        }
    }

    fn build_param_control_fixture(
        single_component: bool,
    ) -> (
        Plugin,
        Arc<Mutex<ParamControlFixtureState>>,
        ComPtr<IComponentHandler>,
        Arc<ControlShared>,
    ) {
        let mut init_state = ParamControlFixtureState::default();
        init_state.values.insert(1, 0.5);
        init_state.values.insert(2, 0.5);
        init_state.values.insert(3, 0.0);
        init_state.values.insert(100, 0.0);
        init_state.component_state = vec![50, 1, 2, 3];
        init_state.controller_state = vec![9, 8, 7];
        let state = Arc::new(Mutex::new(init_state));

        let proc_obj = ComWrapper::new(SplitProcessorFixture {
            state: Arc::clone(&state),
        });
        let ctrl_obj = ComWrapper::new(SplitControllerFixture {
            state: Arc::clone(&state),
        });
        let component = proc_obj.to_com_ptr::<IComponent>().expect("IComponent");
        let processor = proc_obj
            .to_com_ptr::<IAudioProcessor>()
            .expect("IAudioProcessor");
        let controller = ctrl_obj
            .to_com_ptr::<IEditController>()
            .expect("IEditController");

        let host_app = create_host_application();
        let param_mirror = Arc::new(ParameterMirror::default());
        let raw_changes = Arc::new(Mutex::new(Vec::with_capacity(MAX_EDITOR_FEEDBACK)));
        let component_handler = ComWrapper::new(
            ComponentHandler::new(raw_changes).with_parameter_mirror(Arc::clone(&param_mirror)),
        );
        let handler_com = component_handler
            .to_com_ptr::<IComponentHandler>()
            .expect("IComponentHandler");
        let deferred_controller_sync = Arc::new(ArrayQueue::new(MAX_DEFERRED_CONTROLLER_SYNC));
        let info = PluginInfo {
            path: PathBuf::from("/fake/param_control.vst3"),
            name: "ParamControlFixture".into(),
            vendor: "Test".into(),
            version: "1.0".into(),
            category: "Fx".into(),
            uid: "ABCDEF0123456789ABCDEF0123456789".into(),
            audio_inputs: 0,
            audio_outputs: 1,
            has_midi_input: true,
            has_midi_output: false,
            has_gui: false,
        };
        let control = Arc::new(ControlShared {
            controller: Mutex::new(Some(controller.clone())),
            deferred: Arc::clone(&deferred_controller_sync),
            param_mirror,
            is_processing: Arc::new(AtomicBool::new(false)),
            in_process_call: Arc::new(AtomicBool::new(false)),
            data_exchange: host_app.data_exchange(),
            dirty: component_handler.dirty_flag(),
            notifications: component_handler.notification_queue(),
            spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
            units_stale: AtomicBool::new(false),
            component: Mutex::new(Some(component.clone())),
            restart: component_handler.restart_word(),
            lifecycle: AtomicI32::new(0),
            stale: AtomicU8::new(0),
            generation: AtomicU64::new(0),
            control_thread: thread::current().id(),
            editor: EditorShared::unattached(),
            class_uid: info.uid.clone(),
            single_component,
            call_gate: ControlCallGate::new(),
        });
        let internal = PluginImpl {
            component,
            processor,
            controller: Some(controller),
            single_component,
            info: info.clone(),
            compatibility: Vec::new(),
            transport: TransportState::default(),
            continuous_samples: 0,
            latency: 0,
            tail: 0,
            is_active: false,
            is_processing: false,
            sample_rate: 48_000.0,
            block_size: 128,
            applied_setup: None,
            process_mode: crate::plugin::ProcessMode::Realtime,
            process_context_requirements: None,
            prefetchable_support: None,
            sample_size: ProcessingSampleSize::F32,
            supports_f32: true,
            supports_f64: false,
            editor_probe_policy: EditorProbePolicy::ProbeOnLoad,
            bus_activation: BusActivationState {
                audio_inputs: Vec::new(),
                audio_outputs: vec![true],
                event_inputs: vec![true],
                event_outputs: Vec::new(),
            },
            note_tracker: NoteReleaseTracker::new(),
            midi_mapping_cache: MidiMappingCache::default(),
            program_change_cache: Vec::new(),
            live_controllers: ArrayQueue::new(16),
            cache_generations: CacheGenerations::default(),
            defer_cache_rebuilds: false,
            unit_cache: Mutex::new(None),
            process_data: None,
            component_handler: Some(component_handler),
            connection: None,
            pending_param_changes: Vec::with_capacity(MAX_PENDING_PARAM_CHANGES),
            dropped_param_changes: 0,
            gui_param_changes_for_host: Arc::new(Mutex::new(Vec::with_capacity(
                MAX_EDITOR_FEEDBACK,
            ))),
            heard_edits: Vec::new(),
            input_param_changes: ComWrapper::new(ParameterChanges::default()),
            output_param_changes: ComWrapper::new(ParameterChanges::default()),
            deferred_controller_sync,
            control: Arc::clone(&control),
            input_events: create_event_list(),
            output_events: create_event_list(),
            chunk_events: Vec::with_capacity(MAX_QUEUED_EVENTS),
            output_events_owned: Arc::new(ArrayQueue::new(16)),
            #[cfg(target_os = "linux")]
            run_loop: Arc::new(Mutex::new(RunLoopRegistry::default())),
            _factory: None,
            _module: Box::new(StubModule(PathBuf::from("/fake/param_control.vst3"))),
            _host_app: host_app,
            control_thread: thread::current().id(),
        };
        let plugin = Plugin {
            info,
            compatibility: Vec::new(),
            is_processing: false,
            sample_rate: 48_000.0,
            block_size: 128,
            audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(2))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: Some(Box::new(internal)),
        };
        (plugin, state, handler_com, control)
    }

    /// Issue #31: processor-originated `outputParameterChanges` must be staged from DSP without
    /// invoking `IEditController::setParamNormalized` on the DSP thread, delivered to the
    /// controller on the control thread without holding audio locks, kept visible to independent
    /// host observers regardless of drain order, and never turned into editor gestures or
    /// processor input automation.
    #[test]
    fn param_control_issue_31_processor_output_reaches_controller_and_host_observers_independently()
    {
        let control_tid = thread::current().id();
        let (mut plugin, state, _handler, _shared) = build_param_control_fixture(false);
        let link = plugin.control_link().expect("control_link");
        plugin.start_processing().expect("start_processing");

        // Block 1: processor emits two points for meter param 100 (coalesced to 0.72) and one
        // point for param 1 (0.6).
        state.lock().unwrap().scripted_output_points =
            vec![(100, 0, 0.35), (100, 32, 0.72), (1, 16, 0.6)];
        let mut buffers = AudioBuffers::new(0, 2, 64, 48_000.0);
        plugin.process_audio(&mut buffers).expect("process block 1");

        // Immediately after DSP: controller has NOT been called from process().
        assert!(
            state.lock().unwrap().controller_set_calls.is_empty(),
            "DSP thread must never invoke IEditController::setParamNormalized"
        );
        // Meter output must never appear as explicit editor gestures.
        assert!(plugin.take_parameter_edits().is_empty());

        // Host observer drains independently first.
        let mut observed = link.drain_output_parameter_changes();
        observed.sort_by_key(|&(id, _)| id);
        assert_eq!(observed, vec![(1, 0.6), (100, 0.72)]);
        assert!(link.drain_output_parameter_changes().is_empty());

        // Off-control-thread service() must not touch IEditController and must leave data staged.
        let off_thread = thread::scope(|s| s.spawn(|| link.service()).join().unwrap());
        assert_eq!(off_thread, 0);
        assert!(state.lock().unwrap().controller_set_calls.is_empty());

        // Deliver to controller on the control thread while ANOTHER thread holds Mutex<Plugin>
        // (proving delivery does not hold or contend on any audio/Plugin lock).
        let plugin = Arc::new(Mutex::new(plugin));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let delivered = thread::scope(|s| {
            let p = Arc::clone(&plugin);
            s.spawn(move || {
                let _guard = p.lock().unwrap();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();
            let count = link.service();
            release_tx.send(()).unwrap();
            count
        });
        assert_eq!(delivered, 2);
        {
            let s = state.lock().unwrap();
            assert_eq!(s.controller_set_calls.len(), 2);
            assert!(s
                .controller_set_calls
                .iter()
                .all(|&(_, _, tid)| tid == control_tid));
            assert_eq!(s.values.get(&100), Some(&0.72));
            assert_eq!(s.values.get(&1), Some(&0.6));
        }

        // Reverse order on block 2: service controller FIRST, then host observer STILL sees it.
        state.lock().unwrap().controller_set_calls.clear();
        state.lock().unwrap().scripted_output_points = vec![(100, 8, 0.91)];
        plugin
            .lock()
            .unwrap()
            .process_audio(&mut buffers)
            .expect("process block 2");
        assert_eq!(link.service(), 1);
        assert_eq!(state.lock().unwrap().values.get(&100), Some(&0.91));
        assert_eq!(link.drain_output_parameter_changes(), vec![(100, 0.91)]);
        assert!(plugin.lock().unwrap().take_parameter_edits().is_empty());

        // Block 3 with no host inputs: output meter feedback must never loop back into processor
        // inputParameterChanges as automation writes.
        plugin
            .lock()
            .unwrap()
            .process_audio(&mut buffers)
            .expect("process block 3");
        assert!(
            state.lock().unwrap().input_points_per_block[2].is_empty(),
            "output parameter feedback must never become processor input automation"
        );
    }

    /// Issue #43: independent control-thread text formatting/parsing and state capture on
    /// `ControlLink` while another thread holds `Mutex<Plugin>`, parse rejection, preset/state
    /// round trips, and explicit combined-component safety rules during processing.
    #[test]
    fn param_control_issue_43_control_link_text_conversion_state_roundtrip_and_combined_safety() {
        // --- Part 1: Split-component plugin ---
        let (mut plugin, state, _handler, _shared) = build_param_control_fixture(false);
        let link = plugin.control_link().expect("control_link");
        assert!(!link.is_single_component());
        plugin.start_processing().expect("start_processing");
        assert!(link.is_processing());

        let plugin = Arc::new(Mutex::new(plugin));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let (snapshot, saved_blob, preset_path) = thread::scope(|s| {
            let p = Arc::clone(&plugin);
            s.spawn(move || {
                let _guard = p.lock().unwrap();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();

            // Controller text conversion & reads without taking Plugin lock.
            assert_eq!(link.format_parameter(1, 0.5).unwrap(), "50.0%");
            assert!((link.parse_parameter(1, "50.0%").unwrap() - 0.5).abs() < 1e-9);
            assert_eq!(link.format_parameter(3, 0.5).unwrap(), "Saw");
            assert!((link.parse_parameter(3, "Saw").unwrap() - 0.5).abs() < 1e-9);
            assert!((link.get_parameter(1).unwrap() - 0.5).abs() < 1e-9);
            let params = link.get_parameters().unwrap();
            assert_eq!(params.len(), 4);
            assert!(params.iter().find(|p| p.id == 3).unwrap().is_list);

            // Parse and format rejection cases.
            assert!(link.parse_parameter(1, "not-a-value").is_err());
            assert!(link.parse_parameter(1, "out-of-range").is_err());
            assert!(link.parse_parameter(1, "nan").is_err());
            assert!(link.parse_parameter(1, "50\0%").is_err());
            assert!(link.format_parameter(1, 1.5).is_err());
            assert!(link.format_parameter(1, f64::NAN).is_err());

            // Controller-only state capture touches only IEditController, never IComponent.
            let comp_reads_before = state.lock().unwrap().component_get_state_calls;
            let ctrl_only = link.capture_controller_state().unwrap();
            assert_eq!(ctrl_only, Some(vec![9, 8, 7]));
            assert_eq!(
                state.lock().unwrap().component_get_state_calls,
                comp_reads_before
            );

            // Split-component full state capture & vstpreset save while processing.
            let snapshot = link.capture_state().unwrap();
            assert!(!snapshot.single_component);
            assert_eq!(snapshot.component, vec![50, 1, 2, 3]);
            assert_eq!(snapshot.controller, Some(vec![9, 8, 7]));
            let saved_blob = link.save_state().unwrap();
            let preset_path = std::env::temp_dir().join(format!(
                "vst3_host_issue43_{}.vstpreset",
                std::process::id()
            ));
            link.save_vstpreset(&preset_path).unwrap();

            release_tx.send(()).unwrap();
            (snapshot, saved_blob, preset_path)
        });

        // Off-control-thread calls must be rejected cleanly.
        thread::scope(|s| {
            s.spawn(|| {
                assert!(link.format_parameter(1, 0.5).is_err());
                assert!(link.parse_parameter(1, "50.0%").is_err());
                assert!(link.capture_state().is_err());
                assert!(link.capture_controller_state().is_err());
            })
            .join()
            .unwrap();
        });

        // Mutate state then round-trip through Plugin::load_state and Plugin::load_vstpreset.
        {
            let mut s = state.lock().unwrap();
            s.component_state = vec![0];
            s.controller_state = vec![0];
        }
        plugin
            .lock()
            .unwrap()
            .load_state(&saved_blob)
            .expect("load_state roundtrip");
        assert_eq!(state.lock().unwrap().component_state, snapshot.component);
        assert_eq!(
            Some(state.lock().unwrap().controller_state.clone()),
            snapshot.controller
        );
        {
            let mut s = state.lock().unwrap();
            s.component_state = vec![1];
            s.controller_state = vec![2];
        }
        plugin
            .lock()
            .unwrap()
            .load_vstpreset(&preset_path)
            .expect("load_vstpreset roundtrip");
        let _ = std::fs::remove_file(&preset_path);
        assert_eq!(state.lock().unwrap().component_state, snapshot.component);
        assert_eq!(
            Some(state.lock().unwrap().controller_state.clone()),
            snapshot.controller
        );

        // --- Part 2: Combined single-component plugin safety rules ---
        let (mut combined, combined_state, _, _) = build_param_control_fixture(true);
        let combined_link = combined.control_link().expect("combined link");
        assert!(combined_link.is_single_component());
        assert!(!combined_link.is_processing());

        // While stopped: capture_state succeeds with controller == None; capture_controller_state
        // returns Ok(None) without calling IComponent::getState.
        assert_eq!(combined_link.capture_controller_state().unwrap(), None);
        assert_eq!(combined_state.lock().unwrap().component_get_state_calls, 0);
        let stopped_snap = combined_link.capture_state().unwrap();
        assert!(stopped_snap.single_component);
        assert_eq!(stopped_snap.controller, None);
        assert_eq!(stopped_snap.component, vec![50, 1, 2, 3]);

        // While processing: combined component refuses IComponent::getState via ControlLink,
        // while controller-only state safely returns Ok(None) and text conversion stays usable.
        combined.start_processing().expect("start combined");
        assert!(combined_link.is_processing());
        let calls_before = combined_state.lock().unwrap().component_get_state_calls;
        assert!(combined_link.capture_state().is_err());
        assert!(combined_link.save_state().is_err());
        assert_eq!(
            combined_state.lock().unwrap().component_get_state_calls,
            calls_before,
            "combined-component safety guard must refuse before entering IComponent::getState"
        );
        assert_eq!(combined_link.capture_controller_state().unwrap(), None);
        assert_eq!(combined_link.format_parameter(3, 1.0).unwrap(), "Square");
        assert!((combined_link.parse_parameter(3, "Square").unwrap() - 1.0).abs() < 1e-9);
    }

    /// Issue #51: bounded input point queue overflow tracking with same-offset coalescing,
    /// saturated long-drag latest-value preservation, independent mirror lanes/consumers,
    /// mirror saturation counting, and state-restore revision / preset-refresh generation ordering.
    #[test]
    fn param_control_issue_51_bounded_point_queues_coalescing_long_drags_and_revision_ordering() {
        let (mut plugin, state, handler, shared) = build_param_control_fixture(false);
        let link = plugin.control_link().expect("control_link");
        plugin.reserve_input_parameters(2, 3).unwrap();
        plugin.start_processing().expect("start_processing");
        let mut buffers = AudioBuffers::new(0, 2, 64, 48_000.0);

        // 1) Dense automation with repeated offsets + bounded pool overflow:
        // Repeated offsets (0, 10, 20) coalesce in place; 4th offset (30) and 3rd param (3)
        // are refused and counted.
        plugin
            .set_parameter_batch(&[
                ParameterChange::new(1, 0.1, 0),
                ParameterChange::new(1, 0.2, 0),
                ParameterChange::new(1, 0.4, 10),
                ParameterChange::new(1, 0.5, 10),
                ParameterChange::new(1, 0.9, 20),
                ParameterChange::new(1, 1.0, 30), // refused: 4th distinct offset on param 1
                ParameterChange::new(2, 0.3, 0),
                ParameterChange::new(3, 0.7, 0), // refused: 3rd distinct param queue
            ])
            .unwrap();
        plugin.process_audio(&mut buffers).unwrap();
        assert_eq!(plugin.input_parameter_refusals(), 2);
        assert_eq!(
            state.lock().unwrap().input_points_per_block[0],
            vec![(1, 0, 0.2), (1, 10, 0.5), (1, 20, 0.9), (2, 0, 0.3)]
        );

        // 2) Long editor drag saturating raw MAX_EDITOR_FEEDBACK queue:
        // Coalesced mirror retains exact final resting value AND DSP receives it at offset 0.
        unsafe {
            handler.beginEdit(1);
            for i in 0..(MAX_EDITOR_FEEDBACK * 2) {
                let v = i as f64 / (MAX_EDITOR_FEEDBACK * 2) as f64;
                handler.performEdit(1, v);
            }
            handler.performEdit(1, 0.987_654);
            handler.endEdit(1);
        }
        let editor_latest = link
            .latest_parameter_value_for(ParameterFeedbackSource::Editor, 1)
            .expect("editor mirror has coalesced value");
        assert!((editor_latest.value - 0.987_654).abs() < 1e-12);
        plugin.process_audio(&mut buffers).unwrap();
        assert_eq!(
            state.lock().unwrap().input_points_per_block[1],
            vec![(1, 0, 0.987_654)]
        );
        // Draining Editor mirror lane does not touch ProcessorOutput or PresetRefresh lanes.
        let drained_editor = link.drain_parameter_mirror(ParameterFeedbackSource::Editor);
        assert_eq!(drained_editor.len(), 1);
        assert!((drained_editor[0].value - 0.987_654).abs() < 1e-12);

        // 3) State restore revision discards stale pre-restore writes.
        let saved = plugin.save_state().unwrap();
        let rev_before = link.parameter_mirror_stats().restore_revision;
        // Stage pre-restore editor edit, pending host change, and processor output.
        unsafe {
            handler.performEdit(2, 0.11);
        }
        plugin.set_parameter(2, 0.22).unwrap();
        state.lock().unwrap().scripted_output_points = vec![(100, 0, 0.44)];
        plugin.process_audio(&mut buffers).unwrap();
        // Queue another pending change + pre-restore editor edit that haven't been processed yet.
        unsafe {
            handler.performEdit(2, 0.33);
        }
        plugin.set_parameter(2, 0.44).unwrap();
        // Also simulate a late audio-thread deferred sync tagged with the pre-restore revision.
        shared.deferred.force_push((2, 0.99, rev_before));

        // Restore state -> advances restore_revision and discards pre-restore writes.
        plugin.load_state(&saved).expect("load_state");
        let stats_after = link.parameter_mirror_stats();
        assert_eq!(stats_after.restore_revision, rev_before + 1);
        assert!(stats_after.stale_writes_discarded > 0);
        // Pre-restore processor output and editor edits must not surface after restore.
        assert!(link.drain_output_parameter_changes().is_empty());
        assert_eq!(
            link.latest_parameter_value_for(ParameterFeedbackSource::Editor, 2),
            None
        );
        // Post-restore PresetRefresh lane was populated with the restored controller values.
        assert!(link
            .latest_parameter_value_for(ParameterFeedbackSource::PresetRefresh, 1)
            .is_some());
        // Pre-restore pending changes must NOT reach DSP on the next block.
        let block_idx = state.lock().unwrap().input_points_per_block.len();
        plugin.process_audio(&mut buffers).unwrap();
        assert!(state.lock().unwrap().input_points_per_block[block_idx].is_empty());

        // 4) Stale preset refresh generation cannot overwrite a newer edit, and small mirror
        // lanes track saturation overflows explicitly.
        let mirror = ParameterMirror::new(4);
        let (refresh_rev, refresh_gen) = mirror.begin_refresh();
        // Newer editor edit on param 1 and host input on param 2 arrive after refresh started.
        assert!(mirror.record_editor_edit(1, 0.88));
        assert!(mirror.record_host_input(2, 0.77));
        // Stale refresh attempts for params 1 & 2 are rejected; untouched param 3 is accepted.
        assert!(!mirror.record_preset_refresh(1, 0.11, refresh_rev, refresh_gen));
        assert!(!mirror.record_preset_refresh(2, 0.22, refresh_rev, refresh_gen));
        assert!(mirror.record_preset_refresh(3, 0.33, refresh_rev, refresh_gen));
        assert_eq!(mirror.latest(1).unwrap().value, 0.88);
        assert_eq!(mirror.latest(3).unwrap().value, 0.33);
        assert_eq!(mirror.stats().stale_writes_discarded, 2);

        // Saturate the 4-slot processor_output lane with 5 distinct IDs -> 5th overflows.
        let cur_rev = mirror.restore_revision();
        for id in 10..14 {
            assert!(mirror.record_processor_output(id, 0.5, cur_rev));
        }
        assert!(!mirror.record_processor_output(14, 0.5, cur_rev));
        assert_eq!(mirror.stats().processor_output_overflows, 1);
        // Updating an already-tracked parameter still succeeds without overflowing.
        assert!(mirror.record_processor_output(10, 0.9, cur_rev));
        assert_eq!(mirror.stats().processor_output_overflows, 1);
        assert_eq!(
            mirror
                .latest_for(ParameterFeedbackSource::ProcessorOutput, 10)
                .unwrap()
                .value,
            0.9
        );
    }

    /// Issue #55: `Parameter::is_list` reflects VST3 `kIsList` without altering normalization,
    /// and `Plugin::set_parameter_batch` provides atomic bounded admission with sample offsets.
    #[test]
    fn param_control_issue_55_is_list_metadata_and_bounded_atomic_batch_admission() {
        let (mut plugin, state, _handler, _shared) = build_param_control_fixture(false);
        let params = plugin.get_parameters().expect("get_parameters");
        let gain = params.iter().find(|p| p.id == 1).unwrap();
        let octave = params.iter().find(|p| p.id == 2).unwrap();
        let waveform = params.iter().find(|p| p.id == 3).unwrap();

        assert!(!gain.is_list && !gain.is_discrete());
        assert!(!octave.is_list && octave.is_discrete());
        assert!(waveform.is_list && waveform.is_discrete());
        assert_eq!(waveform.step_count, 2);
        assert_eq!(waveform.step_index(0.0), Some(0));
        assert_eq!(waveform.step_index(0.5), Some(1));
        assert_eq!(waveform.step_index(1.0), Some(2));

        plugin.start_processing().expect("start_processing");
        let mut buffers = AudioBuffers::new(0, 2, 64, 48_000.0);

        // Valid batch lands in order with sample offsets on both processor and controller.
        plugin
            .set_parameter_batch(&[
                ParameterChange::new(1, 0.25, 0),
                ParameterChange::new(1, 0.75, 16),
                ParameterChange::new(3, 0.5, 32),
            ])
            .expect("valid batch");
        assert_eq!(plugin.get_parameter(1).unwrap(), 0.75);
        assert_eq!(plugin.get_parameter(3).unwrap(), 0.5);
        plugin.process_audio(&mut buffers).unwrap();
        assert_eq!(
            state.lock().unwrap().input_points_per_block[0],
            vec![(1, 0, 0.25), (1, 16, 0.75), (3, 32, 0.5)]
        );

        // Invalid entry rejects the entire batch atomically (first entry does NOT apply).
        assert!(plugin
            .set_parameter_batch(&[
                ParameterChange::new(1, 0.1, 0),
                ParameterChange::new(2, 1.5, 8),
            ])
            .is_err());
        assert!(plugin
            .set_parameter_batch(&[
                ParameterChange::new(1, 0.1, 0),
                ParameterChange::new(2, 0.5, -1),
            ])
            .is_err());
        assert_eq!(plugin.get_parameter(1).unwrap(), 0.75);

        // Oversized batch (> MAX_PARAMETER_BATCH_SIZE) is rejected cleanly.
        let oversized = vec![ParameterChange::new(1, 0.5, 0); MAX_PARAMETER_BATCH_SIZE + 1];
        assert!(plugin.set_parameter_batch(&oversized).is_err());

        // Full-queue overflow rejects the batch atomically without partial writes.
        let fill = vec![ParameterChange::new(2, 0.25, 0); MAX_PARAMETER_BATCH_SIZE - 1];
        plugin.set_parameter_batch(&fill).expect("fill to cap - 1");
        assert!(plugin
            .set_parameter_batch(&[
                ParameterChange::new(1, 0.99, 0),
                ParameterChange::new(3, 1.0, 4),
            ])
            .is_err());
        // Neither entry from the overflowed batch touched the controller.
        assert_eq!(plugin.get_parameter(1).unwrap(), 0.75);
        assert_eq!(plugin.get_parameter(3).unwrap(), 0.5);
    }
}

#[cfg(test)]
mod linux_run_loop_dispatch_tests {
    use super::*;

    #[test]
    fn run_loop_fd_dispatch_policy_rules() {
        #[cfg(target_os = "linux")]
        let (pollin, pollerr, pollhup, pollnval) =
            (libc::POLLIN, libc::POLLERR, libc::POLLHUP, libc::POLLNVAL);
        #[cfg(not(target_os = "linux"))]
        let (pollin, pollerr, pollhup, pollnval) = (0x0001i16, 0x0008i16, 0x0010i16, 0x0020i16);

        // X11 connections are dispatched when readable AND when revents == 0 (for
        // internally buffered XCB/Xlib events), but NEVER when POLLNVAL is set.
        assert!(should_dispatch_run_loop_fd(RunLoopFdKind::X11Connection, 0));
        assert!(should_dispatch_run_loop_fd(
            RunLoopFdKind::X11Connection,
            pollin
        ));
        assert!(should_dispatch_run_loop_fd(
            RunLoopFdKind::X11Connection,
            pollhup
        ));
        assert!(!should_dispatch_run_loop_fd(
            RunLoopFdKind::X11Connection,
            pollnval
        ));
        assert!(!should_dispatch_run_loop_fd(
            RunLoopFdKind::X11Connection,
            pollin | pollnval
        ));

        // Non-X11 descriptors are ONLY dispatched when poll reports readiness —
        // never when unreadable (revents == 0) and never when POLLNVAL.
        assert!(!should_dispatch_run_loop_fd(RunLoopFdKind::Other, 0));
        assert!(should_dispatch_run_loop_fd(RunLoopFdKind::Other, pollin));
        assert!(should_dispatch_run_loop_fd(RunLoopFdKind::Other, pollerr));
        assert!(should_dispatch_run_loop_fd(RunLoopFdKind::Other, pollhup));
        assert!(!should_dispatch_run_loop_fd(RunLoopFdKind::Other, pollnval));
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;
        use crate::plugin::{Plugin, WindowHandle};
        use std::collections::VecDeque;
        use std::os::raw::c_char;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        use vst3::Steinberg::Linux::{
            FileDescriptor, IEventHandler, IEventHandlerTrait, IRunLoop, IRunLoopTrait,
            ITimerHandler, ITimerHandlerTrait,
        };
        use vst3::{Class, ComRef};

        struct OwnedFd(libc::c_int);

        impl OwnedFd {
            fn close_now(&mut self) {
                if self.0 >= 0 {
                    unsafe {
                        libc::close(self.0);
                    }
                    self.0 = -1;
                }
            }
        }

        impl Drop for OwnedFd {
            fn drop(&mut self) {
                self.close_now();
            }
        }

        fn make_pipe() -> (OwnedFd, OwnedFd) {
            let mut fds = [-1; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            (OwnedFd(fds[0]), OwnedFd(fds[1]))
        }

        fn make_x11_abstract_socket_pair(tag: u32) -> (OwnedFd, OwnedFd) {
            let server = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            assert!(server >= 0);
            let server = OwnedFd(server);

            let name = format!("/tmp/.X11-unix/X{}{}", std::process::id() % 10000, tag);
            let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let sun_path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            let bytes = name.as_bytes();
            addr.sun_path[0] = 0;
            for (dst, &byte) in addr.sun_path[1..1 + bytes.len()].iter_mut().zip(bytes) {
                *dst = byte as c_char;
            }
            let addr_len = (sun_path_offset + 1 + bytes.len()) as libc::socklen_t;

            assert_eq!(
                unsafe {
                    libc::bind(
                        server.0,
                        (&addr as *const libc::sockaddr_un).cast(),
                        addr_len,
                    )
                },
                0,
                "bind abstract X11 test socket failed: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(unsafe { libc::listen(server.0, 4) }, 0);

            let client = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            assert!(client >= 0);
            let client = OwnedFd(client);
            assert_eq!(
                unsafe {
                    libc::connect(
                        client.0,
                        (&addr as *const libc::sockaddr_un).cast(),
                        addr_len,
                    )
                },
                0,
                "connect abstract X11 test socket failed: {}",
                std::io::Error::last_os_error()
            );
            (server, client)
        }

        struct DropOrderModule {
            path: PathBuf,
            log: Arc<Mutex<Vec<&'static str>>>,
        }

        impl VstModule for DropOrderModule {
            fn get_factory(&self) -> Result<*mut IPluginFactory> {
                Err(Error::Other("stub".into()))
            }

            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for DropOrderModule {
            fn drop(&mut self) {
                self.log.lock().unwrap().push("module_drop");
            }
        }

        struct RecordingTimer {
            label: &'static str,
            fires: Arc<AtomicUsize>,
            drop_log: Arc<Mutex<Vec<&'static str>>>,
            unregister_other: Mutex<Option<(ComPtr<IRunLoop>, *mut ITimerHandler)>>,
        }

        unsafe impl Send for RecordingTimer {}
        unsafe impl Sync for RecordingTimer {}

        impl Class for RecordingTimer {
            type Interfaces = (ITimerHandler,);
        }

        impl ITimerHandlerTrait for RecordingTimer {
            unsafe fn onTimer(&self) {
                self.fires.fetch_add(1, Ordering::SeqCst);
                if let Some((run_loop, other)) = self.unregister_other.lock().unwrap().take() {
                    let _ = run_loop.unregisterTimer(other);
                }
            }
        }

        impl Drop for RecordingTimer {
            fn drop(&mut self) {
                self.drop_log.lock().unwrap().push(self.label);
            }
        }

        struct RecordingFdHandler {
            label: &'static str,
            calls: Arc<AtomicUsize>,
            buffered_events: Arc<Mutex<VecDeque<&'static str>>>,
            drained_events: Arc<Mutex<Vec<&'static str>>>,
            drain_one_byte_on_call: bool,
            drop_log: Arc<Mutex<Vec<&'static str>>>,
            unregister_other: Mutex<Option<(ComPtr<IRunLoop>, *mut IEventHandler)>>,
        }

        unsafe impl Send for RecordingFdHandler {}
        unsafe impl Sync for RecordingFdHandler {}

        impl Class for RecordingFdHandler {
            type Interfaces = (IEventHandler,);
        }

        impl IEventHandlerTrait for RecordingFdHandler {
            unsafe fn onFDIsSet(&self, fd: FileDescriptor) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.drain_one_byte_on_call {
                    let mut byte = 0u8;
                    let _ = libc::read(fd, (&mut byte as *mut u8).cast(), 1);
                }
                if let Some(ev) = self.buffered_events.lock().unwrap().pop_front() {
                    self.drained_events.lock().unwrap().push(ev);
                }
                if let Some((run_loop, other)) = self.unregister_other.lock().unwrap().take() {
                    let _ = run_loop.unregisterEventHandler(other);
                }
            }
        }

        impl Drop for RecordingFdHandler {
            fn drop(&mut self) {
                self.drop_log.lock().unwrap().push(self.label);
            }
        }

        struct FakeRunLoopView {
            x11_fd: FileDescriptor,
            x11_calls: Arc<AtomicUsize>,
            x11_buffered: Arc<Mutex<VecDeque<&'static str>>>,
            x11_drained: Arc<Mutex<Vec<&'static str>>>,
            pipe_fd: FileDescriptor,
            pipe_calls: Arc<AtomicUsize>,
            editor_timer_fires: Arc<AtomicUsize>,
            drop_log: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for FakeRunLoopView {
            type Interfaces = (IPlugView,);
        }

        impl IPlugViewTrait for FakeRunLoopView {
            unsafe fn isPlatformTypeSupported(&self, _type: FIDString) -> tresult {
                kResultOk
            }

            unsafe fn attached(&self, _parent: *mut std::ffi::c_void, _type: FIDString) -> tresult {
                kResultOk
            }

            unsafe fn removed(&self) -> tresult {
                // Deliberately omit unregistering to prove `close_editor` cleans up
                // plug-frame registrations without touching host-context ones.
                kResultOk
            }

            unsafe fn onWheel(&self, _distance: f32) -> tresult {
                kResultFalse
            }

            unsafe fn onKeyDown(
                &self,
                _key: char16,
                _key_code: int16,
                _modifiers: int16,
            ) -> tresult {
                kResultFalse
            }

            unsafe fn onKeyUp(&self, _key: char16, _key_code: int16, _modifiers: int16) -> tresult {
                kResultFalse
            }

            unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
                if size.is_null() {
                    return kInvalidArgument;
                }
                *size = ViewRect {
                    left: 0,
                    top: 0,
                    right: 320,
                    bottom: 240,
                };
                kResultOk
            }

            unsafe fn onSize(&self, _new_size: *mut ViewRect) -> tresult {
                kResultOk
            }

            unsafe fn onFocus(&self, _state: TBool) -> tresult {
                kResultOk
            }

            unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
                if let Some(frame_ref) = ComRef::<IPlugFrame>::from_raw(frame) {
                    if let Some(run_loop) = frame_ref.cast::<IRunLoop>() {
                        let x11_handler = ComWrapper::new(RecordingFdHandler {
                            label: "editor_x11_drop",
                            calls: self.x11_calls.clone(),
                            buffered_events: self.x11_buffered.clone(),
                            drained_events: self.x11_drained.clone(),
                            drain_one_byte_on_call: false,
                            drop_log: self.drop_log.clone(),
                            unregister_other: Mutex::new(None),
                        })
                        .to_com_ptr::<IEventHandler>()
                        .unwrap();
                        let pipe_handler = ComWrapper::new(RecordingFdHandler {
                            label: "editor_pipe_drop",
                            calls: self.pipe_calls.clone(),
                            buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                            drained_events: Arc::new(Mutex::new(Vec::new())),
                            drain_one_byte_on_call: true,
                            drop_log: self.drop_log.clone(),
                            unregister_other: Mutex::new(None),
                        })
                        .to_com_ptr::<IEventHandler>()
                        .unwrap();
                        let timer = ComWrapper::new(RecordingTimer {
                            label: "editor_timer_drop",
                            fires: self.editor_timer_fires.clone(),
                            drop_log: self.drop_log.clone(),
                            unregister_other: Mutex::new(None),
                        })
                        .to_com_ptr::<ITimerHandler>()
                        .unwrap();

                        assert_eq!(
                            run_loop.registerEventHandler(x11_handler.as_ptr(), self.x11_fd),
                            kResultOk
                        );
                        assert_eq!(
                            run_loop.registerEventHandler(pipe_handler.as_ptr(), self.pipe_fd),
                            kResultOk
                        );
                        assert_eq!(run_loop.registerTimer(timer.as_ptr(), 1), kResultOk);
                    }
                }
                kResultOk
            }

            unsafe fn canResize(&self) -> tresult {
                kResultFalse
            }

            unsafe fn checkSizeConstraint(&self, _rect: *mut ViewRect) -> tresult {
                kResultOk
            }
        }

        struct RunLoopFixturePlugin {
            host_pipe_fd: FileDescriptor,
            host_pipe_calls: Arc<AtomicUsize>,
            host_timer_fires: Arc<AtomicUsize>,
            editor_x11_fd: Arc<AtomicI32>,
            editor_x11_calls: Arc<AtomicUsize>,
            editor_x11_buffered: Arc<Mutex<VecDeque<&'static str>>>,
            editor_x11_drained: Arc<Mutex<Vec<&'static str>>>,
            editor_pipe_fd: FileDescriptor,
            editor_pipe_calls: Arc<AtomicUsize>,
            editor_timer_fires: Arc<AtomicUsize>,
            drop_log: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for RunLoopFixturePlugin {
            type Interfaces = (IComponent, IAudioProcessor, IEditController);
        }

        impl IPluginBaseTrait for RunLoopFixturePlugin {
            unsafe fn initialize(&self, context: *mut FUnknown) -> tresult {
                let Some(ctx) = ComRef::<FUnknown>::from_raw(context) else {
                    return kInvalidArgument;
                };
                let Some(run_loop) = ctx.cast::<IRunLoop>() else {
                    return kNoInterface;
                };
                let pipe_handler = ComWrapper::new(RecordingFdHandler {
                    label: "host_pipe_drop",
                    calls: self.host_pipe_calls.clone(),
                    buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                    drained_events: Arc::new(Mutex::new(Vec::new())),
                    drain_one_byte_on_call: true,
                    drop_log: self.drop_log.clone(),
                    unregister_other: Mutex::new(None),
                })
                .to_com_ptr::<IEventHandler>()
                .unwrap();
                let timer = ComWrapper::new(RecordingTimer {
                    label: "host_timer_drop",
                    fires: self.host_timer_fires.clone(),
                    drop_log: self.drop_log.clone(),
                    unregister_other: Mutex::new(None),
                })
                .to_com_ptr::<ITimerHandler>()
                .unwrap();

                assert_eq!(
                    run_loop.registerEventHandler(pipe_handler.as_ptr(), self.host_pipe_fd),
                    kResultOk
                );
                assert_eq!(run_loop.registerTimer(timer.as_ptr(), 1), kResultOk);
                kResultOk
            }

            unsafe fn terminate(&self) -> tresult {
                // Deliberately leave host-context registrations behind to verify
                // `PluginImpl::drop` releases them strictly before `_module` drops.
                kResultOk
            }
        }

        impl IComponentTrait for RunLoopFixturePlugin {
            unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
                kNotImplemented
            }
            unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
                kResultOk
            }
            unsafe fn getBusCount(&self, _type: MediaType, _dir: BusDirection) -> int32 {
                0
            }
            unsafe fn getBusInfo(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _bus: *mut BusInfo,
            ) -> tresult {
                kResultFalse
            }
            unsafe fn getRoutingInfo(
                &self,
                _in_info: *mut RoutingInfo,
                _out_info: *mut RoutingInfo,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn activateBus(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _state: TBool,
            ) -> tresult {
                kResultOk
            }
            unsafe fn setActive(&self, _state: TBool) -> tresult {
                kResultOk
            }
            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
        }

        impl IAudioProcessorTrait for RunLoopFixturePlugin {
            unsafe fn setBusArrangements(
                &self,
                _inputs: *mut SpeakerArrangement,
                _num_ins: int32,
                _outputs: *mut SpeakerArrangement,
                _num_outs: int32,
            ) -> tresult {
                kResultOk
            }
            unsafe fn getBusArrangement(
                &self,
                _dir: BusDirection,
                _index: int32,
                _arr: *mut SpeakerArrangement,
            ) -> tresult {
                kResultFalse
            }
            unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
                if symbolic_sample_size == SymbolicSampleSizes_::kSample32 as i32 {
                    kResultTrue
                } else {
                    kResultFalse
                }
            }
            unsafe fn getLatencySamples(&self) -> uint32 {
                0
            }
            unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
                kResultOk
            }
            unsafe fn setProcessing(&self, _state: TBool) -> tresult {
                kResultOk
            }
            unsafe fn process(&self, _data: *mut ProcessData) -> tresult {
                kResultOk
            }
            unsafe fn getTailSamples(&self) -> uint32 {
                0
            }
        }

        impl IEditControllerTrait for RunLoopFixturePlugin {
            unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getParameterCount(&self) -> int32 {
                0
            }
            unsafe fn getParameterInfo(
                &self,
                _param_index: int32,
                _info: *mut ParameterInfo,
            ) -> tresult {
                kResultFalse
            }
            unsafe fn getParamStringByValue(
                &self,
                _id: ParamID,
                _value_normalized: ParamValue,
                _string: *mut String128,
            ) -> tresult {
                kResultFalse
            }
            unsafe fn getParamValueByString(
                &self,
                _id: ParamID,
                _string: *mut TChar,
                _value_normalized: *mut ParamValue,
            ) -> tresult {
                kResultFalse
            }
            unsafe fn normalizedParamToPlain(
                &self,
                _id: ParamID,
                value_normalized: ParamValue,
            ) -> ParamValue {
                value_normalized
            }
            unsafe fn plainParamToNormalized(
                &self,
                _id: ParamID,
                plain_value: ParamValue,
            ) -> ParamValue {
                plain_value
            }
            unsafe fn getParamNormalized(&self, _id: ParamID) -> ParamValue {
                0.0
            }
            unsafe fn setParamNormalized(&self, _id: ParamID, _value: ParamValue) -> tresult {
                kResultOk
            }
            unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
                kResultOk
            }
            unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
                ComWrapper::new(FakeRunLoopView {
                    x11_fd: self.editor_x11_fd.load(Ordering::SeqCst),
                    x11_calls: self.editor_x11_calls.clone(),
                    x11_buffered: self.editor_x11_buffered.clone(),
                    x11_drained: self.editor_x11_drained.clone(),
                    pipe_fd: self.editor_pipe_fd,
                    pipe_calls: self.editor_pipe_calls.clone(),
                    editor_timer_fires: self.editor_timer_fires.clone(),
                    drop_log: self.drop_log.clone(),
                })
                .to_com_ptr::<IPlugView>()
                .unwrap()
                .into_raw()
            }
        }

        #[test]
        fn linux_host_context_and_plug_frame_run_loop_servicing_and_unload_cleanup() {
            let (host_pipe_r, host_pipe_w) = make_pipe();
            let (editor_pipe_r, editor_pipe_w) = make_pipe();
            let (_x11_srv_1, mut x11_cli_1) = make_x11_abstract_socket_pair(1);

            let drop_log = Arc::new(Mutex::new(Vec::new()));
            let host_pipe_calls = Arc::new(AtomicUsize::new(0));
            let host_timer_fires = Arc::new(AtomicUsize::new(0));
            let editor_x11_fd = Arc::new(AtomicI32::new(x11_cli_1.0));
            let editor_x11_calls = Arc::new(AtomicUsize::new(0));
            let editor_x11_buffered = Arc::new(Mutex::new(VecDeque::from([
                "Expose#1",
                "ConfigureNotify#1",
            ])));
            let editor_x11_drained = Arc::new(Mutex::new(Vec::new()));
            let editor_pipe_calls = Arc::new(AtomicUsize::new(0));
            let editor_timer_fires = Arc::new(AtomicUsize::new(0));

            let com_obj = ComWrapper::new(RunLoopFixturePlugin {
                host_pipe_fd: host_pipe_r.0,
                host_pipe_calls: host_pipe_calls.clone(),
                host_timer_fires: host_timer_fires.clone(),
                editor_x11_fd: editor_x11_fd.clone(),
                editor_x11_calls: editor_x11_calls.clone(),
                editor_x11_buffered: editor_x11_buffered.clone(),
                editor_x11_drained: editor_x11_drained.clone(),
                editor_pipe_fd: editor_pipe_r.0,
                editor_pipe_calls: editor_pipe_calls.clone(),
                editor_timer_fires: editor_timer_fires.clone(),
                drop_log: drop_log.clone(),
            });
            let component = com_obj.to_com_ptr::<IComponent>().unwrap();
            let processor = com_obj.to_com_ptr::<IAudioProcessor>().unwrap();
            let controller = com_obj.to_com_ptr::<IEditController>().unwrap();

            let host_app = create_host_application();
            let run_loop = host_app.run_loop();
            let host_ctx = host_app.to_com_ptr::<IHostApplication>().unwrap();
            assert_eq!(
                unsafe { component.initialize(host_ctx.as_ptr().cast::<FUnknown>()) },
                kResultOk
            );

            let editor_resize = Arc::new(Mutex::new(None));
            let plug_frame = create_host_plug_frame(editor_resize.clone(), run_loop.clone());
            let deferred_controller_sync = Arc::new(ArrayQueue::new(MAX_DEFERRED_CONTROLLER_SYNC));
            let info = PluginInfo {
                path: PathBuf::from("/fake/runloop-fixture.vst3"),
                name: "RunLoopFixture".into(),
                vendor: "Test".into(),
                version: "1.0".into(),
                category: "Instrument".into(),
                uid: "11112222333344445555666677778888".into(),
                audio_inputs: 0,
                audio_outputs: 0,
                has_midi_input: false,
                has_midi_output: false,
                has_gui: true,
            };
            let control = Arc::new(ControlShared {
                controller: Mutex::new(Some(controller.clone())),
                deferred: Arc::clone(&deferred_controller_sync),
                param_mirror: Arc::new(ParameterMirror::new(64)),
                is_processing: Arc::new(AtomicBool::new(false)),
                in_process_call: Arc::new(AtomicBool::new(false)),
                data_exchange: host_app.data_exchange(),
                dirty: Arc::new(AtomicBool::new(false)),
                notifications: Arc::new(Mutex::new(Vec::new())),
                spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
                units_stale: AtomicBool::new(false),
                component: Mutex::new(Some(component.clone())),
                restart: Arc::new(AtomicI32::new(0)),
                lifecycle: AtomicI32::new(0),
                stale: AtomicU8::new(0),
                generation: AtomicU64::new(0),
                control_thread: thread::current().id(),
                editor: EditorShared {
                    view: Mutex::new(EditorView {
                        view: None,
                        scale: 1.0,
                    }),
                    plug_frame,
                    editor_resize,
                    run_loop: run_loop.clone(),
                    probe_policy: EditorProbePolicy::ProbeOnLoad,
                    capability: AtomicU8::new(encode_editor_capability(
                        EditorCapability::Supported,
                    )),
                },
                class_uid: info.uid.clone(),
                single_component: true,
                call_gate: ControlCallGate::new(),
            });
            let internal = PluginImpl {
                component,
                processor,
                controller: Some(controller),
                single_component: true,
                info: info.clone(),
                compatibility: Vec::new(),
                transport: crate::transport::TransportState::default(),
                continuous_samples: 0,
                latency: 0,
                tail: 0,
                is_active: false,
                is_processing: false,
                sample_rate: 48_000.0,
                block_size: 512,
                applied_setup: None,
                process_mode: crate::plugin::ProcessMode::Realtime,
                process_context_requirements: None,
                prefetchable_support: None,
                sample_size: ProcessingSampleSize::F32,
                supports_f32: true,
                supports_f64: false,
                editor_probe_policy: EditorProbePolicy::ProbeOnLoad,
                bus_activation: BusActivationState::default(),
                note_tracker: NoteReleaseTracker::new(),
                midi_mapping_cache: MidiMappingCache::default(),
                program_change_cache: Vec::new(),
                live_controllers: ArrayQueue::new(16),
                cache_generations: CacheGenerations::default(),
                defer_cache_rebuilds: false,
                unit_cache: Mutex::new(None),
                process_data: None,
                component_handler: None,
                connection: None,
                pending_param_changes: Vec::new(),
                dropped_param_changes: 0,
                gui_param_changes_for_host: Arc::new(Mutex::new(Vec::new())),
                heard_edits: Vec::new(),
                input_param_changes: ComWrapper::new(ParameterChanges::default()),
                output_param_changes: ComWrapper::new(ParameterChanges::default()),
                deferred_controller_sync,
                control,
                input_events: create_event_list(),
                output_events: create_event_list(),
                chunk_events: Vec::new(),
                output_events_owned: Arc::new(ArrayQueue::new(16)),
                run_loop,
                _factory: None,
                _module: Box::new(DropOrderModule {
                    path: PathBuf::from("/fake/runloop-fixture.vst3"),
                    log: drop_log.clone(),
                }),
                _host_app: host_app,
                control_thread: thread::current().id(),
            };
            let mut plugin = Plugin {
                info,
                compatibility: Vec::new(),
                is_processing: false,
                sample_rate: 48_000.0,
                block_size: 512,
                audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(2))),
                parameter_change_callback: None,
                audio_callback: None,
                internal: Some(Box::new(internal)),
            };
            let link = plugin.control_link().expect("in-process control link");

            // 1. Before editor opens: host-context timer fires when due; unreadable
            // host-context pipe does NOT spin.
            thread::sleep(Duration::from_millis(5));
            link.service_run_loop();
            assert_eq!(host_timer_fires.load(Ordering::SeqCst), 1);
            assert_eq!(host_pipe_calls.load(Ordering::SeqCst), 0);

            // Make host-context pipe readable -> serviced by Plugin::service_run_loop.
            let b = [1u8];
            assert_eq!(
                unsafe { libc::write(host_pipe_w.0, b.as_ptr().cast(), 1) },
                1
            );
            plugin.service_run_loop();
            assert_eq!(host_pipe_calls.load(Ordering::SeqCst), 1);
            // Once drained, further ticks must NOT spin the pipe.
            plugin.service_run_loop();
            assert_eq!(host_pipe_calls.load(Ordering::SeqCst), 1);

            // 2. Open editor: registers X11 socket (0 bytes on wire, 2 internally
            // buffered events), non-X11 pipe (unreadable), and editor timer.
            let fake_parent = WindowHandle::from_x11(0x1234);
            plugin.open_editor(fake_parent).expect("open editor");
            thread::sleep(Duration::from_millis(5));

            // Two ticks drain both internally buffered X11 events (once per tick)
            // without any bytes on the socket, while non-X11 pipes stay at 0 spins.
            link.service_run_loop();
            assert_eq!(editor_x11_calls.load(Ordering::SeqCst), 1);
            assert_eq!(editor_pipe_calls.load(Ordering::SeqCst), 0);
            assert_eq!(host_pipe_calls.load(Ordering::SeqCst), 1);
            assert!(editor_timer_fires.load(Ordering::SeqCst) >= 1);
            assert!(host_timer_fires.load(Ordering::SeqCst) >= 2);

            link.service_run_loop();
            assert_eq!(editor_x11_calls.load(Ordering::SeqCst), 2);
            assert_eq!(
                *editor_x11_drained.lock().unwrap(),
                vec!["Expose#1", "ConfigureNotify#1"]
            );
            assert_eq!(editor_pipe_calls.load(Ordering::SeqCst), 0);

            // Writing a byte to the non-X11 editor pipe triggers it exactly once.
            assert_eq!(
                unsafe { libc::write(editor_pipe_w.0, b.as_ptr().cast(), 1) },
                1
            );
            link.service_run_loop();
            assert_eq!(editor_pipe_calls.load(Ordering::SeqCst), 1);
            link.service_run_loop();
            assert_eq!(editor_pipe_calls.load(Ordering::SeqCst), 1);

            // 3. Close editor and close its X11 socket: plug-frame registrations are
            // cleaned up immediately, while host-context registrations keep running.
            plugin.close_editor().expect("close editor");
            x11_cli_1.close_now();
            {
                let drops = drop_log.lock().unwrap();
                assert!(drops.contains(&"editor_x11_drop"));
                assert!(drops.contains(&"editor_pipe_drop"));
                assert!(drops.contains(&"editor_timer_drop"));
                assert!(!drops.contains(&"host_pipe_drop"));
                assert!(!drops.contains(&"host_timer_drop"));
            }

            let x11_calls_before = editor_x11_calls.load(Ordering::SeqCst);
            let editor_timer_before = editor_timer_fires.load(Ordering::SeqCst);
            let host_timer_before = host_timer_fires.load(Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            link.service_run_loop();
            assert_eq!(editor_x11_calls.load(Ordering::SeqCst), x11_calls_before);
            assert_eq!(
                editor_timer_fires.load(Ordering::SeqCst),
                editor_timer_before
            );
            assert!(
                host_timer_fires.load(Ordering::SeqCst) > host_timer_before,
                "host-context timer must continue firing after editor close"
            );

            // 4. Reopen editor with a fresh X11 socket and verify buffered events drain again.
            let (_x11_srv_2, x11_cli_2) = make_x11_abstract_socket_pair(2);
            editor_x11_fd.store(x11_cli_2.0, Ordering::SeqCst);
            editor_x11_buffered.lock().unwrap().push_back("Expose#2");
            plugin
                .open_editor(WindowHandle::from_x11(0x1234))
                .expect("reopen editor");
            link.service_run_loop();
            assert_eq!(
                *editor_x11_drained.lock().unwrap(),
                vec!["Expose#1", "ConfigureNotify#1", "Expose#2"]
            );
            plugin.close_editor().expect("close reopened editor");

            // 5. Unload plugin: remaining host-context COM objects must drop strictly
            // BEFORE the module unloads, and a surviving ControlLink becomes a no-op.
            drop(plugin);
            {
                let drops = drop_log.lock().unwrap();
                let module_pos = drops
                    .iter()
                    .position(|&entry| entry == "module_drop")
                    .expect("module dropped");
                let host_pipe_pos = drops
                    .iter()
                    .position(|&entry| entry == "host_pipe_drop")
                    .expect("host pipe handler dropped");
                let host_timer_pos = drops
                    .iter()
                    .position(|&entry| entry == "host_timer_drop")
                    .expect("host timer handler dropped");
                assert!(
                    host_pipe_pos < module_pos && host_timer_pos < module_pos,
                    "host-context run-loop handlers must drop before module unload: {drops:?}"
                );
            }

            let host_timer_after_unload = host_timer_fires.load(Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            link.service_run_loop();
            assert_eq!(
                host_timer_fires.load(Ordering::SeqCst),
                host_timer_after_unload
            );
        }

        #[test]
        fn linux_run_loop_skips_pollnval_bounds_per_tick_work_and_handles_reentrant_unregister() {
            // 1. Closed X11 fd (POLLNVAL) must never be dispatched.
            let host_app = create_host_application();
            let run_loop_reg = host_app.run_loop();
            let run_loop = host_app
                .to_com_ptr::<IHostApplication>()
                .unwrap()
                .cast::<IRunLoop>()
                .unwrap();

            let (_srv, mut cli) = make_x11_abstract_socket_pair(3);
            let x11_calls = Arc::new(AtomicUsize::new(0));
            let x11_handler = ComWrapper::new(RecordingFdHandler {
                label: "nval_x11",
                calls: x11_calls.clone(),
                buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                drained_events: Arc::new(Mutex::new(Vec::new())),
                drain_one_byte_on_call: false,
                drop_log: Arc::new(Mutex::new(Vec::new())),
                unregister_other: Mutex::new(None),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            assert_eq!(
                unsafe { run_loop.registerEventHandler(x11_handler.as_ptr(), cli.0) },
                kResultOk
            );
            // Close the underlying fd without unregistering -> poll() reports POLLNVAL.
            cli.close_now();
            service_editor_run_loop(&run_loop_reg);
            assert_eq!(
                x11_calls.load(Ordering::SeqCst),
                0,
                "POLLNVAL on a closed X11 fd must not invoke onFDIsSet"
            );
            host_app.shutdown_run_loop();

            // 2. Bounded per-tick timer and handler dispatch with round-robin fairness.
            let host_app = create_host_application();
            let run_loop_reg = host_app.run_loop();
            let run_loop = host_app
                .to_com_ptr::<IHostApplication>()
                .unwrap()
                .cast::<IRunLoop>()
                .unwrap();

            let total = MAX_RUN_LOOP_TIMERS_PER_TICK + 16;
            let timer_fires = Arc::new(AtomicUsize::new(0));
            let mut timer_holders = Vec::with_capacity(total);
            for _ in 0..total {
                let t = ComWrapper::new(RecordingTimer {
                    label: "bounded_timer",
                    fires: timer_fires.clone(),
                    drop_log: Arc::new(Mutex::new(Vec::new())),
                    unregister_other: Mutex::new(None),
                })
                .to_com_ptr::<ITimerHandler>()
                .unwrap();
                assert_eq!(
                    unsafe { run_loop.registerTimer(t.as_ptr(), 1_000) },
                    kResultOk
                );
                timer_holders.push(t);
            }
            // Force all timers due simultaneously.
            {
                let mut reg = run_loop_reg.lock().unwrap();
                let past = std::time::Instant::now() - Duration::from_secs(1);
                for timer in &mut reg.timers {
                    timer.due = past;
                }
            }
            service_editor_run_loop(&run_loop_reg);
            assert_eq!(
                timer_fires.load(Ordering::SeqCst),
                MAX_RUN_LOOP_TIMERS_PER_TICK,
                "single tick must cap timer work at MAX_RUN_LOOP_TIMERS_PER_TICK"
            );
            service_editor_run_loop(&run_loop_reg);
            assert_eq!(
                timer_fires.load(Ordering::SeqCst),
                total,
                "deferred timers must complete on the next tick without starvation"
            );

            // Bounded FD handler dispatch (80 live X11 sockets -> 64 on tick 1, 16 on tick 2).
            let handler_total = MAX_RUN_LOOP_HANDLERS_PER_TICK + 16;
            let (_x11_srv, x11_cli) = make_x11_abstract_socket_pair(4);
            let mut dup_fds = Vec::with_capacity(handler_total);
            let mut per_handler_calls = Vec::with_capacity(handler_total);
            let mut handler_holders = Vec::with_capacity(handler_total);
            for _ in 0..handler_total {
                let dup_fd = unsafe { libc::dup(x11_cli.0) };
                assert!(dup_fd >= 0);
                dup_fds.push(OwnedFd(dup_fd));
                let calls = Arc::new(AtomicUsize::new(0));
                let h = ComWrapper::new(RecordingFdHandler {
                    label: "bounded_fd",
                    calls: calls.clone(),
                    buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                    drained_events: Arc::new(Mutex::new(Vec::new())),
                    drain_one_byte_on_call: false,
                    drop_log: Arc::new(Mutex::new(Vec::new())),
                    unregister_other: Mutex::new(None),
                })
                .to_com_ptr::<IEventHandler>()
                .unwrap();
                assert_eq!(
                    unsafe { run_loop.registerEventHandler(h.as_ptr(), dup_fd) },
                    kResultOk
                );
                per_handler_calls.push(calls);
                handler_holders.push(h);
            }
            service_editor_run_loop(&run_loop_reg);
            let tick1_total: usize = per_handler_calls
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .sum();
            assert_eq!(tick1_total, MAX_RUN_LOOP_HANDLERS_PER_TICK);
            service_editor_run_loop(&run_loop_reg);
            assert!(
                per_handler_calls
                    .iter()
                    .all(|c| c.load(Ordering::SeqCst) >= 1),
                "every registered X11 handler must be serviced across ticks via round-robin"
            );
            host_app.shutdown_run_loop();
            drop(handler_holders);
            drop(timer_holders);
            drop(dup_fds);

            // 3. Re-entrant unregistration during callback skips the unregistered peer.
            let host_app = create_host_application();
            let run_loop_reg = host_app.run_loop();
            let run_loop = host_app
                .to_com_ptr::<IHostApplication>()
                .unwrap()
                .cast::<IRunLoop>()
                .unwrap();

            let timer_a_fires = Arc::new(AtomicUsize::new(0));
            let timer_b_fires = Arc::new(AtomicUsize::new(0));
            let timer_b = ComWrapper::new(RecordingTimer {
                label: "reentrant_timer_b",
                fires: timer_b_fires.clone(),
                drop_log: Arc::new(Mutex::new(Vec::new())),
                unregister_other: Mutex::new(None),
            })
            .to_com_ptr::<ITimerHandler>()
            .unwrap();
            let timer_a = ComWrapper::new(RecordingTimer {
                label: "reentrant_timer_a",
                fires: timer_a_fires.clone(),
                drop_log: Arc::new(Mutex::new(Vec::new())),
                unregister_other: Mutex::new(Some((run_loop.clone(), timer_b.as_ptr()))),
            })
            .to_com_ptr::<ITimerHandler>()
            .unwrap();
            unsafe {
                assert_eq!(run_loop.registerTimer(timer_a.as_ptr(), 1), kResultOk);
                assert_eq!(run_loop.registerTimer(timer_b.as_ptr(), 1), kResultOk);
            }

            let (_x11_srv_r, x11_cli_r) = make_x11_abstract_socket_pair(5);
            let fd_a_calls = Arc::new(AtomicUsize::new(0));
            let fd_b_calls = Arc::new(AtomicUsize::new(0));
            let fd_b = ComWrapper::new(RecordingFdHandler {
                label: "reentrant_fd_b",
                calls: fd_b_calls.clone(),
                buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                drained_events: Arc::new(Mutex::new(Vec::new())),
                drain_one_byte_on_call: false,
                drop_log: Arc::new(Mutex::new(Vec::new())),
                unregister_other: Mutex::new(None),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            let fd_a = ComWrapper::new(RecordingFdHandler {
                label: "reentrant_fd_a",
                calls: fd_a_calls.clone(),
                buffered_events: Arc::new(Mutex::new(VecDeque::new())),
                drained_events: Arc::new(Mutex::new(Vec::new())),
                drain_one_byte_on_call: false,
                drop_log: Arc::new(Mutex::new(Vec::new())),
                unregister_other: Mutex::new(Some((run_loop.clone(), fd_b.as_ptr()))),
            })
            .to_com_ptr::<IEventHandler>()
            .unwrap();
            unsafe {
                assert_eq!(
                    run_loop.registerEventHandler(fd_a.as_ptr(), x11_cli_r.0),
                    kResultOk
                );
                assert_eq!(
                    run_loop.registerEventHandler(fd_b.as_ptr(), x11_cli_r.0),
                    kResultOk
                );
            }

            thread::sleep(Duration::from_millis(5));
            service_editor_run_loop(&run_loop_reg);
            assert_eq!(timer_a_fires.load(Ordering::SeqCst), 1);
            assert_eq!(
                timer_b_fires.load(Ordering::SeqCst),
                0,
                "timer unregistered re-entrantly during the same tick must not fire"
            );
            assert_eq!(fd_a_calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                fd_b_calls.load(Ordering::SeqCst),
                0,
                "event handler unregistered re-entrantly during the same tick must not fire"
            );
            host_app.shutdown_run_loop();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unnecessary_cast)]
mod audio_topology_fixture_tests {
    use super::*;
    use crate::audio::{
        BusDirection as PublicBusDirection, MediaType as PublicMediaType, PlanarInPlaceBus,
    };
    use crate::plugin::{Plugin, WindowHandle};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use vst3::Class;

    struct StubModule(PathBuf);
    impl VstModule for StubModule {
        fn get_factory(&self) -> Result<*mut IPluginFactory> {
            Err(Error::Other("stub module".into()))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    fn write_vst_name(dst: &mut String128, text: &str) {
        dst.fill(0);
        for (slot, unit) in dst.iter_mut().zip(text.encode_utf16()) {
            *slot = unit as TChar;
        }
    }

    #[derive(Clone)]
    struct FixtureBusSpec {
        name: String,
        channels: i32,
        bus_type: BusType,
        flags: u32,
        arrangement: u64,
    }

    #[derive(Default)]
    struct ProcessObservation {
        num_samples: i32,
        num_inputs: i32,
        num_outputs: i32,
        inputs_null: bool,
        outputs_null: bool,
        in_ptrs: Vec<Vec<usize>>,
        out_ptrs: Vec<Vec<usize>>,
        in_silence_flags: Vec<u64>,
    }

    struct DynamicFixtureState {
        audio_inputs: Vec<FixtureBusSpec>,
        audio_outputs: Vec<FixtureBusSpec>,
        event_inputs: Vec<FixtureBusSpec>,
        event_outputs: Vec<FixtureBusSpec>,
        supports_f32: bool,
        supports_f64: bool,
        latency: u32,
        tail: u32,
        prefetchable: u32,
        gain: f32,
        sidechain_offset: f32,
        mark_output_ch1_silent: bool,
        observations: Vec<ProcessObservation>,
        handler: Option<ComPtr<IComponentHandler>>,
    }

    impl DynamicFixtureState {
        fn stereo_effect_with_sidechain_and_events() -> Self {
            Self {
                audio_inputs: vec![
                    FixtureBusSpec {
                        name: "Main In".into(),
                        channels: 2,
                        bus_type: BusTypes_::kMain as BusType,
                        flags: BusInfo_::BusFlags_::kDefaultActive as u32,
                        arrangement: PublicSpeakerArrangement::STEREO.raw(),
                    },
                    FixtureBusSpec {
                        name: "Sidechain".into(),
                        channels: 2,
                        bus_type: BusTypes_::kAux as BusType,
                        flags: 0,
                        arrangement: PublicSpeakerArrangement::STEREO.raw(),
                    },
                ],
                audio_outputs: vec![FixtureBusSpec {
                    name: "Main Out".into(),
                    channels: 2,
                    bus_type: BusTypes_::kMain as BusType,
                    flags: BusInfo_::BusFlags_::kDefaultActive as u32,
                    arrangement: PublicSpeakerArrangement::STEREO.raw(),
                }],
                event_inputs: vec![
                    FixtureBusSpec {
                        name: "Main MIDI".into(),
                        channels: 16,
                        bus_type: BusTypes_::kMain as BusType,
                        flags: BusInfo_::BusFlags_::kDefaultActive as u32,
                        arrangement: 0,
                    },
                    FixtureBusSpec {
                        name: "Aux MPE".into(),
                        channels: 4,
                        bus_type: BusTypes_::kAux as BusType,
                        flags: 0,
                        arrangement: 0,
                    },
                ],
                event_outputs: vec![FixtureBusSpec {
                    name: "Arp Out".into(),
                    channels: 16,
                    bus_type: BusTypes_::kMain as BusType,
                    flags: BusInfo_::BusFlags_::kDefaultActive as u32,
                    arrangement: 0,
                }],
                supports_f32: true,
                supports_f64: true,
                latency: 128,
                tail: 256,
                prefetchable: ePrefetchableSupport_::kIsYetPrefetchable as u32,
                gain: 2.0,
                sidechain_offset: 0.0,
                mark_output_ch1_silent: false,
                observations: Vec::new(),
                handler: None,
            }
        }
    }

    struct DynamicAudioFixture {
        state: Arc<Mutex<DynamicFixtureState>>,
    }

    impl Class for DynamicAudioFixture {
        type Interfaces = (
            IComponent,
            IAudioProcessor,
            IPrefetchableSupport,
            IEditController,
            IUnitInfo,
            IMidiMapping,
        );
    }

    impl IPluginBaseTrait for DynamicAudioFixture {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    impl IComponentTrait for DynamicAudioFixture {
        unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
            kResultFalse
        }
        unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
            kResultOk
        }
        unsafe fn getBusCount(&self, media_type: MediaType, dir: BusDirection) -> int32 {
            let st = self.state.lock().unwrap();
            match (media_type as u32, dir as u32) {
                (t, d) if t == kAudio as u32 && d == kInput as u32 => st.audio_inputs.len() as i32,
                (t, d) if t == kAudio as u32 && d == kOutput as u32 => {
                    st.audio_outputs.len() as i32
                }
                (t, d) if t == kEvent as u32 && d == kInput as u32 => st.event_inputs.len() as i32,
                (t, d) if t == kEvent as u32 && d == kOutput as u32 => {
                    st.event_outputs.len() as i32
                }
                _ => 0,
            }
        }
        unsafe fn getBusInfo(
            &self,
            media_type: MediaType,
            dir: BusDirection,
            index: int32,
            bus: *mut BusInfo,
        ) -> tresult {
            if bus.is_null() || index < 0 {
                return kInvalidArgument;
            }
            let st = self.state.lock().unwrap();
            let list = match (media_type as u32, dir as u32) {
                (t, d) if t == kAudio as u32 && d == kInput as u32 => &st.audio_inputs,
                (t, d) if t == kAudio as u32 && d == kOutput as u32 => &st.audio_outputs,
                (t, d) if t == kEvent as u32 && d == kInput as u32 => &st.event_inputs,
                (t, d) if t == kEvent as u32 && d == kOutput as u32 => &st.event_outputs,
                _ => return kInvalidArgument,
            };
            let Some(spec) = list.get(index as usize) else {
                return kInvalidArgument;
            };
            let info = &mut *bus;
            info.mediaType = media_type;
            info.direction = dir;
            info.channelCount = spec.channels;
            info.busType = spec.bus_type;
            info.flags = spec.flags;
            write_vst_name(&mut info.name, &spec.name);
            kResultOk
        }
        unsafe fn getRoutingInfo(
            &self,
            _in_info: *mut RoutingInfo,
            _out_info: *mut RoutingInfo,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn activateBus(
            &self,
            _media_type: MediaType,
            _dir: BusDirection,
            _index: int32,
            _state: TBool,
        ) -> tresult {
            kResultOk
        }
        unsafe fn setActive(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
    }

    impl IAudioProcessorTrait for DynamicAudioFixture {
        unsafe fn setBusArrangements(
            &self,
            _inputs: *mut SpeakerArrangement,
            _num_ins: int32,
            _outputs: *mut SpeakerArrangement,
            _num_outs: int32,
        ) -> tresult {
            kResultOk
        }
        unsafe fn getBusArrangement(
            &self,
            dir: BusDirection,
            index: int32,
            arr: *mut SpeakerArrangement,
        ) -> tresult {
            if arr.is_null() || index < 0 {
                return kInvalidArgument;
            }
            let st = self.state.lock().unwrap();
            let list = if dir == kInput as BusDirection {
                &st.audio_inputs
            } else {
                &st.audio_outputs
            };
            if let Some(spec) = list.get(index as usize) {
                *arr = spec.arrangement;
                kResultOk
            } else {
                kResultFalse
            }
        }
        unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
            let st = self.state.lock().unwrap();
            let supported = (symbolic_sample_size == SymbolicSampleSizes_::kSample32 as int32
                && st.supports_f32)
                || (symbolic_sample_size == SymbolicSampleSizes_::kSample64 as int32
                    && st.supports_f64);
            if supported {
                kResultTrue
            } else {
                kResultFalse
            }
        }
        unsafe fn getLatencySamples(&self) -> uint32 {
            self.state.lock().unwrap().latency
        }
        unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
            kResultOk
        }
        unsafe fn setProcessing(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn process(&self, data: *mut ProcessData) -> tresult {
            let data = &mut *data;
            let mut st = self.state.lock().unwrap();
            let mut obs = ProcessObservation {
                num_samples: data.numSamples,
                num_inputs: data.numInputs,
                num_outputs: data.numOutputs,
                inputs_null: data.inputs.is_null(),
                outputs_null: data.outputs.is_null(),
                in_ptrs: Vec::new(),
                out_ptrs: Vec::new(),
                in_silence_flags: Vec::new(),
            };
            let frames = data.numSamples.max(0) as usize;
            let is_f64 = data.symbolicSampleSize == SymbolicSampleSizes_::kSample64 as i32;

            if frames == 0 {
                st.observations.push(obs);
                return kResultOk;
            }

            let in_buses = if data.numInputs > 0 && !data.inputs.is_null() {
                std::slice::from_raw_parts(data.inputs, data.numInputs as usize)
            } else {
                &[]
            };
            let out_buses = if data.numOutputs > 0 && !data.outputs.is_null() {
                std::slice::from_raw_parts_mut(data.outputs, data.numOutputs as usize)
            } else {
                &mut []
            };

            for bus in in_buses {
                obs.in_silence_flags.push(bus.silenceFlags);
                let chs = bus.numChannels.max(0) as usize;
                let mut bus_ptrs = Vec::with_capacity(chs);
                if is_f64 && !bus.__field0.channelBuffers64.is_null() {
                    let raw = std::slice::from_raw_parts(bus.__field0.channelBuffers64, chs);
                    bus_ptrs.extend(raw.iter().map(|&p| p as usize));
                } else if !is_f64 && !bus.__field0.channelBuffers32.is_null() {
                    let raw = std::slice::from_raw_parts(bus.__field0.channelBuffers32, chs);
                    bus_ptrs.extend(raw.iter().map(|&p| p as usize));
                }
                obs.in_ptrs.push(bus_ptrs);
            }
            for bus in out_buses.iter() {
                let chs = bus.numChannels.max(0) as usize;
                let mut bus_ptrs = Vec::with_capacity(chs);
                if is_f64 && !bus.__field0.channelBuffers64.is_null() {
                    let raw = std::slice::from_raw_parts(bus.__field0.channelBuffers64, chs);
                    bus_ptrs.extend(raw.iter().map(|&p| p as usize));
                } else if !is_f64 && !bus.__field0.channelBuffers32.is_null() {
                    let raw = std::slice::from_raw_parts(bus.__field0.channelBuffers32, chs);
                    bus_ptrs.extend(raw.iter().map(|&p| p as usize));
                }
                obs.out_ptrs.push(bus_ptrs);
            }

            // Simulate HALion-style plugin writing junk into inactive output bus scratch buffers
            // (bus 1+) while computing main bus 0 output = input * gain + sidechain.
            let gain = st.gain;
            let sc_offset = st.sidechain_offset;
            let mark_silent = st.mark_output_ch1_silent;

            if !out_buses.is_empty() {
                let out0 = &mut out_buses[0];
                let out0_chs = out0.numChannels.max(0) as usize;
                let in0_chs = in_buses
                    .first()
                    .map_or(0, |b| b.numChannels.max(0) as usize);
                let in1_chs = in_buses.get(1).map_or(0, |b| b.numChannels.max(0) as usize);

                if is_f64 {
                    let out_raw =
                        std::slice::from_raw_parts(out0.__field0.channelBuffers64, out0_chs);
                    for (ch, &out_ptr) in out_raw.iter().enumerate() {
                        let out_slice = std::slice::from_raw_parts_mut(out_ptr, frames);
                        for (f, out_sample) in out_slice.iter_mut().enumerate() {
                            let mut val = 0.0f64;
                            if in0_chs > 0 && !in_buses[0].__field0.channelBuffers64.is_null() {
                                let in_raw = std::slice::from_raw_parts(
                                    in_buses[0].__field0.channelBuffers64,
                                    in0_chs,
                                );
                                let src_ch = ch.min(in0_chs - 1);
                                let in_slice = std::slice::from_raw_parts(in_raw[src_ch], frames);
                                val = in_slice[f] * f64::from(gain);
                            }
                            if in1_chs > 0
                                && !in_buses[1].__field0.channelBuffers64.is_null()
                                && (in_buses[1].silenceFlags & 1) == 0
                            {
                                let sc_raw = std::slice::from_raw_parts(
                                    in_buses[1].__field0.channelBuffers64,
                                    in1_chs,
                                );
                                let sc_slice = std::slice::from_raw_parts(sc_raw[0], frames);
                                val += sc_slice[f] + f64::from(sc_offset);
                            }
                            *out_sample = val;
                        }
                    }
                } else {
                    let out_raw =
                        std::slice::from_raw_parts(out0.__field0.channelBuffers32, out0_chs);
                    for (ch, &out_ptr) in out_raw.iter().enumerate() {
                        let out_slice = std::slice::from_raw_parts_mut(out_ptr, frames);
                        for (f, out_sample) in out_slice.iter_mut().enumerate() {
                            let mut val = 0.0f32;
                            if in0_chs > 0 && !in_buses[0].__field0.channelBuffers32.is_null() {
                                let in_raw = std::slice::from_raw_parts(
                                    in_buses[0].__field0.channelBuffers32,
                                    in0_chs,
                                );
                                let src_ch = ch.min(in0_chs - 1);
                                let in_slice = std::slice::from_raw_parts(in_raw[src_ch], frames);
                                val = in_slice[f] * gain;
                            }
                            if in1_chs > 0
                                && !in_buses[1].__field0.channelBuffers32.is_null()
                                && (in_buses[1].silenceFlags & 1) == 0
                            {
                                let sc_raw = std::slice::from_raw_parts(
                                    in_buses[1].__field0.channelBuffers32,
                                    in1_chs,
                                );
                                let sc_slice = std::slice::from_raw_parts(sc_raw[0], frames);
                                val += sc_slice[f] + sc_offset;
                            }
                            *out_sample = val;
                        }
                    }
                    // Write sentinel values into any inactive output bus 1+ scratch to prove
                    // independent scratch isolation.
                    for extra in out_buses.iter_mut().skip(1) {
                        let chs = extra.numChannels.max(0) as usize;
                        if chs > 0 && !extra.__field0.channelBuffers32.is_null() {
                            let raw =
                                std::slice::from_raw_parts(extra.__field0.channelBuffers32, chs);
                            for &p in raw {
                                std::slice::from_raw_parts_mut(p, frames).fill(99.0);
                            }
                        }
                    }
                }
                if mark_silent && out0_chs > 1 {
                    out_buses[0].silenceFlags |= 1u64 << 1;
                }
            }

            st.observations.push(obs);
            kResultOk
        }
        unsafe fn getTailSamples(&self) -> uint32 {
            self.state.lock().unwrap().tail
        }
    }

    impl IPrefetchableSupportTrait for DynamicAudioFixture {
        unsafe fn getPrefetchableSupport(&self, prefetchable: *mut PrefetchableSupport) -> tresult {
            if !prefetchable.is_null() {
                *prefetchable = self.state.lock().unwrap().prefetchable;
            }
            kResultOk
        }
    }

    impl IEditControllerTrait for DynamicAudioFixture {
        unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getParameterCount(&self) -> int32 {
            0
        }
        unsafe fn getParameterInfo(&self, _index: int32, _info: *mut ParameterInfo) -> tresult {
            kInvalidArgument
        }
        unsafe fn getParamStringByValue(
            &self,
            _id: ParamID,
            _value: ParamValue,
            _string: *mut String128,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn getParamValueByString(
            &self,
            _id: ParamID,
            _string: *mut TChar,
            _value: *mut ParamValue,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn normalizedParamToPlain(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn plainParamToNormalized(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn getParamNormalized(&self, _id: ParamID) -> ParamValue {
            0.0
        }
        unsafe fn setParamNormalized(&self, _id: ParamID, _value: ParamValue) -> tresult {
            kResultOk
        }
        unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
            let mut st = self.state.lock().unwrap();
            st.handler = vst3::ComRef::from_raw(handler).map(|r| r.to_com_ptr());
            kResultOk
        }
        unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
            ptr::null_mut()
        }
    }

    impl IUnitInfoTrait for DynamicAudioFixture {
        unsafe fn getUnitCount(&self) -> int32 {
            0
        }
        unsafe fn getUnitInfo(&self, _unit_index: int32, _info: *mut UnitInfo) -> tresult {
            kInvalidArgument
        }
        unsafe fn getProgramListCount(&self) -> int32 {
            0
        }
        unsafe fn getProgramListInfo(
            &self,
            _list_index: int32,
            _info: *mut ProgramListInfo,
        ) -> tresult {
            kInvalidArgument
        }
        unsafe fn getProgramName(
            &self,
            _list_id: ProgramListID,
            _program_index: int32,
            _name: *mut String128,
        ) -> tresult {
            kInvalidArgument
        }
        unsafe fn getProgramInfo(
            &self,
            _list_id: ProgramListID,
            _program_index: int32,
            _attribute_id: vst3::Steinberg::Vst::CString,
            _attribute_value: *mut String128,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn hasProgramPitchNames(
            &self,
            _list_id: ProgramListID,
            _program_index: int32,
        ) -> tresult {
            kResultFalse
        }
        unsafe fn getProgramPitchName(
            &self,
            _list_id: ProgramListID,
            _program_index: int32,
            _midi_pitch: int16,
            _name: *mut String128,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn getSelectedUnit(&self) -> UnitID {
            0
        }
        unsafe fn selectUnit(&self, _unit_id: UnitID) -> tresult {
            kResultOk
        }
        unsafe fn getUnitByBus(
            &self,
            _type: MediaType,
            _dir: BusDirection,
            _bus_index: int32,
            _channel: int32,
            _unit_id: *mut UnitID,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn setUnitProgramData(
            &self,
            _list_or_unit_id: int32,
            _program_index: int32,
            _data: *mut IBStream,
        ) -> tresult {
            kNotImplemented
        }
    }

    impl IMidiMappingTrait for DynamicAudioFixture {
        unsafe fn getMidiControllerAssignment(
            &self,
            _bus_index: int32,
            _channel: int16,
            _midi_controller_number: CtrlNumber,
            _id: *mut ParamID,
        ) -> tresult {
            kResultFalse
        }
    }

    /// Separate COM controller + connection point for testing split-component architecture and
    /// lazy/one-shot/attach-dependent editor views (#46 + #48).
    struct EditorControllerStats {
        create_view_calls: AtomicUsize,
        attach_calls: AtomicUsize,
        remove_calls: AtomicUsize,
        pre_attach_get_size_calls: AtomicUsize,
        post_attach_get_size_calls: AtomicUsize,
    }

    impl Default for EditorControllerStats {
        fn default() -> Self {
            Self {
                create_view_calls: AtomicUsize::new(0),
                attach_calls: AtomicUsize::new(0),
                remove_calls: AtomicUsize::new(0),
                pre_attach_get_size_calls: AtomicUsize::new(0),
                post_attach_get_size_calls: AtomicUsize::new(0),
            }
        }
    }

    struct AttachDependentView {
        stats: Arc<EditorControllerStats>,
        attached: AtomicBool,
        size: (i32, i32),
        resizable: bool,
    }

    impl Class for AttachDependentView {
        type Interfaces = (IPlugView,);
    }

    impl IPlugViewTrait for AttachDependentView {
        unsafe fn isPlatformTypeSupported(&self, _type: FIDString) -> tresult {
            kResultOk
        }
        unsafe fn attached(&self, _parent: *mut std::ffi::c_void, _type: FIDString) -> tresult {
            self.attached.store(true, Ordering::Release);
            self.stats.attach_calls.fetch_add(1, Ordering::AcqRel);
            kResultOk
        }
        unsafe fn removed(&self) -> tresult {
            self.attached.store(false, Ordering::Release);
            self.stats.remove_calls.fetch_add(1, Ordering::AcqRel);
            kResultOk
        }
        unsafe fn onWheel(&self, _distance: f32) -> tresult {
            kResultFalse
        }
        unsafe fn onKeyDown(&self, _key: char16, _key_code: int16, _modifiers: int16) -> tresult {
            kResultFalse
        }
        unsafe fn onKeyUp(&self, _key: char16, _key_code: int16, _modifiers: int16) -> tresult {
            kResultFalse
        }
        unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
            if !self.attached.load(Ordering::Acquire) {
                self.stats
                    .pre_attach_get_size_calls
                    .fetch_add(1, Ordering::AcqRel);
                return kResultFalse;
            }
            self.stats
                .post_attach_get_size_calls
                .fetch_add(1, Ordering::AcqRel);
            if !size.is_null() {
                (*size).left = 0;
                (*size).top = 0;
                (*size).right = self.size.0;
                (*size).bottom = self.size.1;
            }
            kResultOk
        }
        unsafe fn onSize(&self, _new_size: *mut ViewRect) -> tresult {
            kResultOk
        }
        unsafe fn onFocus(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn setFrame(&self, _frame: *mut IPlugFrame) -> tresult {
            kResultOk
        }
        unsafe fn canResize(&self) -> tresult {
            if self.resizable {
                kResultTrue
            } else {
                kResultFalse
            }
        }
        unsafe fn checkSizeConstraint(&self, _rect: *mut ViewRect) -> tresult {
            kResultOk
        }
    }

    struct SplitEditorController {
        stats: Arc<EditorControllerStats>,
        max_views: usize,
        size: (i32, i32),
        resizable: bool,
    }

    impl Class for SplitEditorController {
        type Interfaces = (IEditController, IConnectionPoint);
    }

    impl IPluginBaseTrait for SplitEditorController {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    impl IEditControllerTrait for SplitEditorController {
        unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getParameterCount(&self) -> int32 {
            0
        }
        unsafe fn getParameterInfo(&self, _index: int32, _info: *mut ParameterInfo) -> tresult {
            kInvalidArgument
        }
        unsafe fn getParamStringByValue(
            &self,
            _id: ParamID,
            _value: ParamValue,
            _string: *mut String128,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn getParamValueByString(
            &self,
            _id: ParamID,
            _string: *mut TChar,
            _value: *mut ParamValue,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn normalizedParamToPlain(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn plainParamToNormalized(&self, _id: ParamID, value: ParamValue) -> ParamValue {
            value
        }
        unsafe fn getParamNormalized(&self, _id: ParamID) -> ParamValue {
            0.0
        }
        unsafe fn setParamNormalized(&self, _id: ParamID, _value: ParamValue) -> tresult {
            kResultOk
        }
        unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
            kResultOk
        }
        unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
            let n = self.stats.create_view_calls.fetch_add(1, Ordering::AcqRel);
            if n >= self.max_views {
                return ptr::null_mut();
            }
            let view = ComWrapper::new(AttachDependentView {
                stats: Arc::clone(&self.stats),
                attached: AtomicBool::new(false),
                size: self.size,
                resizable: self.resizable,
            });
            view.to_com_ptr::<IPlugView>()
                .map_or(ptr::null_mut(), ComPtr::into_raw)
        }
    }

    impl IConnectionPointTrait for SplitEditorController {
        unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }
        unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }
        unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
            kResultOk
        }
    }

    struct SplitProcessorOnly {
        state: Arc<Mutex<DynamicFixtureState>>,
    }

    impl Class for SplitProcessorOnly {
        type Interfaces = (IComponent, IAudioProcessor, IConnectionPoint);
    }

    impl IPluginBaseTrait for SplitProcessorOnly {
        unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
            kResultOk
        }
        unsafe fn terminate(&self) -> tresult {
            kResultOk
        }
    }

    impl IComponentTrait for SplitProcessorOnly {
        unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
            kResultOk
        }
        unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
            kResultOk
        }
        unsafe fn getBusCount(&self, media_type: MediaType, dir: BusDirection) -> int32 {
            let st = self.state.lock().unwrap();
            match (media_type as u32, dir as u32) {
                (t, d) if t == kAudio as u32 && d == kInput as u32 => st.audio_inputs.len() as i32,
                (t, d) if t == kAudio as u32 && d == kOutput as u32 => {
                    st.audio_outputs.len() as i32
                }
                (t, d) if t == kEvent as u32 && d == kInput as u32 => st.event_inputs.len() as i32,
                (t, d) if t == kEvent as u32 && d == kOutput as u32 => {
                    st.event_outputs.len() as i32
                }
                _ => 0,
            }
        }
        unsafe fn getBusInfo(
            &self,
            media_type: MediaType,
            dir: BusDirection,
            index: int32,
            bus: *mut BusInfo,
        ) -> tresult {
            DynamicAudioFixture {
                state: Arc::clone(&self.state),
            }
            .getBusInfo(media_type, dir, index, bus)
        }
        unsafe fn getRoutingInfo(
            &self,
            _in_info: *mut RoutingInfo,
            _out_info: *mut RoutingInfo,
        ) -> tresult {
            kNotImplemented
        }
        unsafe fn activateBus(
            &self,
            _media_type: MediaType,
            _dir: BusDirection,
            _index: int32,
            _state: TBool,
        ) -> tresult {
            kResultOk
        }
        unsafe fn setActive(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
        unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
            kResultOk
        }
    }

    impl IAudioProcessorTrait for SplitProcessorOnly {
        unsafe fn setBusArrangements(
            &self,
            _inputs: *mut SpeakerArrangement,
            _num_ins: int32,
            _outputs: *mut SpeakerArrangement,
            _num_outs: int32,
        ) -> tresult {
            kResultOk
        }
        unsafe fn getBusArrangement(
            &self,
            dir: BusDirection,
            index: int32,
            arr: *mut SpeakerArrangement,
        ) -> tresult {
            DynamicAudioFixture {
                state: Arc::clone(&self.state),
            }
            .getBusArrangement(dir, index, arr)
        }
        unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
            DynamicAudioFixture {
                state: Arc::clone(&self.state),
            }
            .canProcessSampleSize(symbolic_sample_size)
        }
        unsafe fn getLatencySamples(&self) -> uint32 {
            self.state.lock().unwrap().latency
        }
        unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
            kResultOk
        }
        unsafe fn setProcessing(&self, _state: TBool) -> tresult {
            kResultOk
        }
        unsafe fn process(&self, data: *mut ProcessData) -> tresult {
            DynamicAudioFixture {
                state: Arc::clone(&self.state),
            }
            .process(data)
        }
        unsafe fn getTailSamples(&self) -> uint32 {
            self.state.lock().unwrap().tail
        }
    }

    impl IConnectionPointTrait for SplitProcessorOnly {
        unsafe fn connect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }
        unsafe fn disconnect(&self, _other: *mut IConnectionPoint) -> tresult {
            kResultOk
        }
        unsafe fn notify(&self, _message: *mut IMessage) -> tresult {
            kResultOk
        }
    }

    fn assemble_plugin(
        component: ComPtr<IComponent>,
        processor: ComPtr<IAudioProcessor>,
        controller: Option<ComPtr<IEditController>>,
        single_component: bool,
        connection: Option<ConnectionPair>,
        editor_probe_policy: EditorProbePolicy,
        block_size: usize,
    ) -> Plugin {
        let (sample_size, supports_f32, supports_f64) =
            unsafe { PluginImpl::select_sample_size(&processor).expect("sample size") };
        let prefetchable_support = unsafe { PluginImpl::query_prefetchable_support(&component) };
        let host_app = create_host_application();
        let parameter_changes = Arc::new(Mutex::new(Vec::with_capacity(MAX_EDITOR_FEEDBACK)));
        let component_handler = ComWrapper::new(ComponentHandler::new(parameter_changes));
        if let Some(ref ctrl) = controller {
            if let Some(handler_ptr) = component_handler.as_com_ref::<IComponentHandler>() {
                unsafe {
                    ctrl.setComponentHandler(handler_ptr.as_ptr());
                }
            }
        }
        let editor_capability = match editor_probe_policy {
            EditorProbePolicy::Lazy => {
                if controller.is_some() {
                    EditorCapability::Unprobed
                } else {
                    EditorCapability::Unsupported
                }
            }
            EditorProbePolicy::ProbeOnLoad => {
                let supported = controller.as_ref().is_some_and(|ctrl| unsafe {
                    ComPtr::<IPlugView>::from_raw(ctrl.createView(c"editor".as_ptr())).is_some()
                });
                if supported {
                    EditorCapability::Supported
                } else {
                    EditorCapability::Unsupported
                }
            }
        };
        let audio_inputs = unsafe { component.getBusCount(kAudio as i32, kInput as i32).max(0) };
        let audio_outputs = unsafe { component.getBusCount(kAudio as i32, kOutput as i32).max(0) };
        let has_midi_input = unsafe { component.getBusCount(kEvent as i32, kInput as i32) > 0 };
        let has_midi_output = unsafe { component.getBusCount(kEvent as i32, kOutput as i32) > 0 };
        let info = PluginInfo {
            path: PathBuf::from("/fake/topology.vst3"),
            name: "TopologyFixture".into(),
            vendor: "Test".into(),
            version: "1.0".into(),
            category: "Fx".into(),
            uid: "ABCDEF0123456789ABCDEF0123456789".into(),
            audio_inputs: audio_inputs as u32,
            audio_outputs: audio_outputs as u32,
            has_midi_input,
            has_midi_output,
            has_gui: editor_capability == EditorCapability::Supported,
        };
        let deferred_controller_sync = Arc::new(ArrayQueue::new(MAX_DEFERRED_CONTROLLER_SYNC));
        let control = Arc::new(ControlShared {
            controller: Mutex::new(controller.clone()),
            deferred: Arc::clone(&deferred_controller_sync),
            param_mirror: Arc::new(ParameterMirror::new(64)),
            is_processing: Arc::new(AtomicBool::new(false)),
            in_process_call: Arc::new(AtomicBool::new(false)),
            data_exchange: host_app.data_exchange(),
            dirty: component_handler.dirty_flag(),
            notifications: component_handler.notification_queue(),
            spare: Mutex::new(Vec::with_capacity(MAX_HOST_NOTIFICATIONS)),
            units_stale: AtomicBool::new(false),
            component: Mutex::new(Some(component.clone())),
            restart: component_handler.restart_word(),
            lifecycle: AtomicI32::new(0),
            stale: AtomicU8::new(0),
            generation: AtomicU64::new(0),
            control_thread: thread::current().id(),
            editor: EditorShared::unattached_with_policy(editor_probe_policy, editor_capability),
            class_uid: info.uid.clone(),
            single_component,
            call_gate: ControlCallGate::new(),
        });
        let bus_activation =
            unsafe { PluginImpl::activate_default_buses(&component).expect("activate defaults") };
        let mut internal = PluginImpl {
            component,
            processor,
            controller,
            single_component,
            info: info.clone(),
            compatibility: Vec::new(),
            transport: crate::transport::TransportState::default(),
            continuous_samples: 0,
            latency: 0,
            tail: 0,
            is_active: false,
            is_processing: false,
            sample_rate: 48_000.0,
            block_size,
            applied_setup: None,
            process_mode: crate::plugin::ProcessMode::Realtime,
            process_context_requirements: None,
            prefetchable_support,
            sample_size,
            supports_f32,
            supports_f64,
            editor_probe_policy,
            bus_activation,
            note_tracker: NoteReleaseTracker::new(),
            midi_mapping_cache: MidiMappingCache::default(),
            program_change_cache: Vec::new(),
            live_controllers: ArrayQueue::new(16),
            cache_generations: CacheGenerations::default(),
            defer_cache_rebuilds: false,
            unit_cache: Mutex::new(None),
            process_data: None,
            component_handler: Some(component_handler),
            connection,
            pending_param_changes: Vec::with_capacity(MAX_PENDING_PARAM_CHANGES),
            dropped_param_changes: 0,
            gui_param_changes_for_host: Arc::new(Mutex::new(Vec::new())),
            heard_edits: Vec::new(),
            input_param_changes: ComWrapper::new(ParameterChanges::default()),
            output_param_changes: ComWrapper::new(ParameterChanges::default()),
            deferred_controller_sync,
            control,
            input_events: create_event_list(),
            output_events: create_event_list(),
            chunk_events: Vec::with_capacity(MAX_QUEUED_EVENTS),
            output_events_owned: Arc::new(ArrayQueue::new(16)),
            #[cfg(target_os = "linux")]
            run_loop: Arc::new(Mutex::new(RunLoopRegistry::default())),
            _factory: None,
            _module: Box::new(StubModule(PathBuf::from("/fake/topology.vst3"))),
            _host_app: host_app,
            control_thread: thread::current().id(),
        };
        internal.setup_processing().expect("setup_processing");
        internal.activate().expect("activate");
        let output_channels = internal.output_channel_count().max(2);
        Plugin {
            info: internal.info.clone(),
            compatibility: Vec::new(),
            is_processing: false,
            sample_rate: 48_000.0,
            block_size,
            audio_levels: Arc::new(Mutex::new(crate::audio::AudioLevels::new(output_channels))),
            parameter_change_callback: None,
            audio_callback: None,
            internal: Some(Box::new(internal)),
        }
    }

    #[test]
    fn live_event_bus_topology_and_reconfiguration_refresh() {
        let state = Arc::new(Mutex::new(
            DynamicFixtureState::stereo_effect_with_sidechain_and_events(),
        ));
        let obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let mut plugin = assemble_plugin(
            obj.to_com_ptr::<IComponent>().unwrap(),
            obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            64,
        );

        // Initial live event bus layout: main input active, aux input inactive, main output active.
        let events = plugin.event_bus_layout().unwrap();
        assert_eq!(events.inputs.len(), 2);
        assert_eq!(events.inputs[0].index, 0);
        assert_eq!(events.inputs[0].name, "Main MIDI");
        assert_eq!(events.inputs[0].channel_count, 16);
        assert_eq!(events.inputs[0].bus_type, PublicBusType::Main);
        assert!(events.inputs[0].active);
        assert!(events.inputs[0].is_default_active());

        assert_eq!(events.inputs[1].index, 1);
        assert_eq!(events.inputs[1].name, "Aux MPE");
        assert_eq!(events.inputs[1].channel_count, 4);
        assert_eq!(events.inputs[1].bus_type, PublicBusType::Aux);
        assert!(!events.inputs[1].active);

        assert_eq!(events.outputs.len(), 1);
        assert_eq!(events.outputs[0].name, "Arp Out");
        assert!(events.outputs[0].active);

        // Existing audio_bus_layout API is preserved alongside full bus_topology().
        let audio_layout = plugin.audio_bus_layout().unwrap();
        let topo = plugin.bus_topology().unwrap();
        assert_eq!(topo.audio_bus_layout(), audio_layout);
        assert_eq!(topo.event_bus_layout(), events);
        assert_eq!(topo.audio_inputs[0].name, "Main In");
        assert_eq!(topo.audio_inputs[1].name, "Sidechain");
        assert_eq!(
            topo.audio_inputs[0].arrangement,
            PublicSpeakerArrangement::STEREO
        );

        // Activate Aux event input bus -> live layout updates immediately.
        plugin
            .set_bus_active(PublicMediaType::Event, PublicBusDirection::Input, 1, true)
            .unwrap();
        assert!(plugin.event_bus_layout().unwrap().inputs[1].active);

        // Mutate fixture topology & metadata, then trigger kIoChanged | kIoTitlesChanged |
        // kLatencyChanged | kPrefetchableSupportChanged through restartComponent.
        {
            let mut st = state.lock().unwrap();
            st.event_inputs[0].name = "Renamed MIDI".into();
            st.event_outputs.push(FixtureBusSpec {
                name: "Sync Out".into(),
                channels: 1,
                bus_type: BusTypes_::kAux as BusType,
                flags: BusInfo_::BusFlags_::kDefaultActive as u32,
                arrangement: 0,
            });
            st.audio_outputs.push(FixtureBusSpec {
                name: "Aux Out".into(),
                channels: 2,
                bus_type: BusTypes_::kAux as BusType,
                flags: 0,
                arrangement: PublicSpeakerArrangement::STEREO.raw(),
            });
            st.latency = 512;
            st.tail = 1024;
            st.prefetchable = ePrefetchableSupport_::kIsNeverPrefetchable as u32;
            let handler = st.handler.clone().expect("component handler installed");
            drop(st);
            unsafe {
                handler.restartComponent(
                    RestartFlags_::kIoChanged
                        | RestartFlags_::kIoTitlesChanged
                        | RestartFlags_::kLatencyChanged
                        | RestartFlags_::kPrefetchableSupportChanged,
                );
            }
        }

        let flags = plugin.service_host_requests().unwrap();
        assert!(flags.io_changed());
        assert!(flags.io_titles_changed());
        assert!(flags.latency_changed());
        assert!(flags.prefetchable_support_changed());

        let meta = plugin.refresh_metadata().unwrap();
        assert_eq!(meta.info.audio_outputs, 2);
        assert_eq!(plugin.info().audio_outputs, 2);
        assert_eq!(meta.topology.event_inputs[0].name, "Renamed MIDI");
        assert_eq!(meta.topology.event_outputs.len(), 2);
        assert_eq!(meta.topology.event_outputs[1].name, "Sync Out");
        assert!(meta.topology.event_outputs[1].active);
        assert_eq!(meta.capabilities.latency_samples, 512);
        assert_eq!(meta.capabilities.tail_samples, 1024);
        assert_eq!(
            meta.capabilities.prefetchable_support,
            Some(ePrefetchableSupport_::kIsNeverPrefetchable as u32)
        );
    }

    #[test]
    fn capabilities_distinguish_single_split_and_processor_only_architectures() {
        let state = Arc::new(Mutex::new(
            DynamicFixtureState::stereo_effect_with_sidechain_and_events(),
        ));

        // 1. Single-component fixture with IUnitInfo + IMidiMapping.
        let single_obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let single = assemble_plugin(
            single_obj.to_com_ptr::<IComponent>().unwrap(),
            single_obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            single_obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            64,
        );
        let caps = single.capabilities().unwrap();
        assert_eq!(caps.hosting_mode, HostingMode::InProcess);
        assert_eq!(
            caps.controller_architecture,
            ControllerArchitecture::SingleComponent
        );
        assert!(!caps.supports_independent_controller);
        assert!(!caps.has_connection_point);
        assert!(caps.supports_control_link);
        assert_eq!(caps.sample_precision, SamplePrecision::F32);
        assert!(caps.supports_f32);
        assert!(caps.supports_f64);
        assert!(caps.supports_units);
        assert!(caps.supports_midi_mapping);
        assert!(caps.supports_in_place_processing);

        // 2. Split-component fixture with separate IComponent + IEditController + IConnectionPoint.
        let proc_obj = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let ctrl_stats = Arc::new(EditorControllerStats::default());
        let ctrl_obj = ComWrapper::new(SplitEditorController {
            stats: Arc::clone(&ctrl_stats),
            max_views: 1,
            size: (640, 480),
            resizable: true,
        });
        let conn = unsafe {
            ConnectionPair::connect_with_policy(
                proc_obj.to_com_ptr::<IConnectionPoint>().unwrap(),
                ctrl_obj.to_com_ptr::<IConnectionPoint>().unwrap(),
                crate::host::ConnectionPolicy::Proxy,
            )
        };
        let split = assemble_plugin(
            proc_obj.to_com_ptr::<IComponent>().unwrap(),
            proc_obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            ctrl_obj.to_com_ptr::<IEditController>(),
            false,
            conn,
            EditorProbePolicy::Lazy,
            64,
        );
        let split_caps = split.capabilities().unwrap();
        assert_eq!(
            split_caps.controller_architecture,
            ControllerArchitecture::SplitComponent
        );
        assert!(split_caps.supports_independent_controller);
        assert!(split_caps.has_connection_point);
        assert_eq!(split_caps.editor_probe_policy, EditorProbePolicy::Lazy);
        assert_eq!(split_caps.editor_capability, EditorCapability::Unprobed);

        // 3. Processor-only fixture (no controller).
        let proc_only_obj = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let proc_only = assemble_plugin(
            proc_only_obj.to_com_ptr::<IComponent>().unwrap(),
            proc_only_obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            None,
            false,
            None,
            EditorProbePolicy::Lazy,
            64,
        );
        let po_caps = proc_only.capabilities().unwrap();
        assert_eq!(
            po_caps.controller_architecture,
            ControllerArchitecture::ProcessorOnly
        );
        assert!(!po_caps.supports_independent_controller);
        assert_eq!(po_caps.editor_capability, EditorCapability::Unsupported);
    }

    #[test]
    fn borrowed_planar_out_of_place_sidechain_inactive_buses_chunking_and_zero_frame_flush() {
        let mut init = DynamicFixtureState::stereo_effect_with_sidechain_and_events();
        init.audio_outputs.push(FixtureBusSpec {
            name: "Inactive Aux Out".into(),
            channels: 2,
            bus_type: BusTypes_::kAux as BusType,
            flags: 0,
            arrangement: PublicSpeakerArrangement::STEREO.raw(),
        });
        let state = Arc::new(Mutex::new(init));
        let obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let mut plugin = assemble_plugin(
            obj.to_com_ptr::<IComponent>().unwrap(),
            obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            16, // Small block size to exercise multi-chunk planar processing
        );
        plugin.start_processing().unwrap();

        // 1. Out-of-place planar with bus 1 inactive on both sides + partial frame count (8 < 16).
        let in_l = [0.25f32; 16];
        let in_r = [-0.5f32; 16];
        let mut out_l = [7.0f32; 16];
        let mut out_r = [7.0f32; 16];
        let mut aux_out_l = [5.0f32; 16];
        let mut aux_out_r = [5.0f32; 16];
        let expected_out_l_ptr = out_l.as_mut_ptr() as usize;
        let expected_out_r_ptr = out_r.as_mut_ptr() as usize;
        {
            let in0_chs: [&[f32]; 2] = [&in_l, &in_r];
            let mut out0_chs: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
            let mut out1_chs: [&mut [f32]; 2] = [&mut aux_out_l, &mut aux_out_r];
            let inputs = [
                PlanarInputBus::active(&in0_chs),
                PlanarInputBus::inactive(&[]),
            ];
            let mut outputs = [
                PlanarOutputBus::active(&mut out0_chs),
                PlanarOutputBus::inactive(&mut out1_chs),
            ];
            let mut planar = PlanarAudioBuffers::new(&inputs, &mut outputs, 8);
            plugin.process_planar(&mut planar).unwrap();
        }
        // First 8 samples processed in zero-copy output, tail samples untouched; inactive output silenced
        // even though the fixture wrote 99.0 into its scratch bus!
        assert!(out_l[..8].iter().all(|&v| (v - 0.5).abs() < 1e-6));
        assert!(out_l[8..].iter().all(|&v| (v - 7.0).abs() < 1e-6));
        assert!(out_r[..8].iter().all(|&v| (v + 1.0).abs() < 1e-6));
        assert!(aux_out_l[..8].iter().all(|&v| v == 0.0));
        assert!(aux_out_r[..8].iter().all(|&v| v == 0.0));
        {
            let st = state.lock().unwrap();
            let obs = st.observations.last().unwrap();
            assert_eq!(obs.num_samples, 8);
            assert_eq!(obs.out_ptrs[0][0], expected_out_l_ptr);
            assert_eq!(obs.out_ptrs[0][1], expected_out_r_ptr);
            assert_ne!(obs.in_ptrs[0][0], in_l.as_ptr() as usize);
        }

        // 2. Activate sidechain input bus 1 and process 40 frames (chunked as 16 + 16 + 8).
        plugin.stop_processing().unwrap();
        plugin
            .set_bus_active(PublicMediaType::Audio, PublicBusDirection::Input, 1, true)
            .unwrap();
        plugin.start_processing().unwrap();

        let big_in_l = [0.25f32; 40];
        let big_in_r = [0.5f32; 40];
        let sc_l = [0.1f32; 40];
        let sc_r = [0.1f32; 40];
        let mut big_out_l = [0.0f32; 40];
        let mut big_out_r = [0.0f32; 40];
        {
            let in0_chs: [&[f32]; 2] = [&big_in_l, &big_in_r];
            let in1_chs: [&[f32]; 2] = [&sc_l, &sc_r];
            let mut out0_chs: [&mut [f32]; 2] = [&mut big_out_l, &mut big_out_r];
            let mut empty_out: [&mut [f32]; 0] = [];
            let inputs = [
                PlanarInputBus::active(&in0_chs),
                PlanarInputBus::active(&in1_chs),
            ];
            let mut outputs = [
                PlanarOutputBus::active(&mut out0_chs),
                PlanarOutputBus::inactive(&mut empty_out),
            ];
            let mut planar = PlanarAudioBuffers::new(&inputs, &mut outputs, 40);
            plugin.process_planar(&mut planar).unwrap();
        }
        assert!(big_out_l.iter().all(|&v| (v - 0.6).abs() < 1e-6));
        assert!(big_out_r.iter().all(|&v| (v - 1.1).abs() < 1e-6));

        // 3. Zero-frame flush must hide audio I/O pointers per VST3 contract.
        {
            let in0_chs: [&[f32]; 2] = [&big_in_l, &big_in_r];
            let in1_chs: [&[f32]; 2] = [&sc_l, &sc_r];
            let mut out0_chs: [&mut [f32]; 2] = [&mut big_out_l, &mut big_out_r];
            let mut empty_out: [&mut [f32]; 0] = [];
            let inputs = [
                PlanarInputBus::active(&in0_chs),
                PlanarInputBus::active(&in1_chs),
            ];
            let mut outputs = [
                PlanarOutputBus::active(&mut out0_chs),
                PlanarOutputBus::inactive(&mut empty_out),
            ];
            let mut planar = PlanarAudioBuffers::new(&inputs, &mut outputs, 0);
            plugin.process_planar(&mut planar).unwrap();
        }
        {
            let st = state.lock().unwrap();
            let obs = st.observations.last().unwrap();
            assert_eq!(obs.num_samples, 0);
            assert_eq!(obs.num_inputs, 0);
            assert_eq!(obs.num_outputs, 0);
            assert!(obs.inputs_null);
            assert!(obs.outputs_null);
        }
    }

    #[test]
    fn in_place_planar_zero_copy_sidechain_silence_flags_and_pointer_restoration() {
        let state = Arc::new(Mutex::new(
            DynamicFixtureState::stereo_effect_with_sidechain_and_events(),
        ));
        let obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let mut plugin = assemble_plugin(
            obj.to_com_ptr::<IComponent>().unwrap(),
            obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            32,
        );
        assert!(plugin.supports_in_place_processing());
        plugin.start_processing().unwrap();

        // 1. Matching bus 0 in-place with inactive sidechain bus 1: verify exact pointer aliasing
        // (input ptr == output ptr == caller slice ptr) and independent scratch for inactive bus 1.
        let mut ch_l = [0.25f32; 16];
        let mut ch_r = [0.5f32; 16];
        let ptr_l = ch_l.as_mut_ptr() as usize;
        let ptr_r = ch_r.as_mut_ptr() as usize;
        {
            let mut bus0_chs: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let mut buses = [PlanarInPlaceBus::active(&mut bus0_chs)];
            let aux = [PlanarInputBus::inactive(&[])];
            let mut in_place = PlanarInPlaceBuffers::with_aux_inputs(&mut buses, &aux, 16);
            plugin.process_planar_in_place(&mut in_place).unwrap();
        }
        assert!(ch_l.iter().all(|&v| (v - 0.5).abs() < 1e-6));
        assert!(ch_r.iter().all(|&v| (v - 1.0).abs() < 1e-6));
        {
            let st = state.lock().unwrap();
            let obs = st.observations.last().unwrap();
            assert_eq!(obs.in_ptrs[0][0], ptr_l);
            assert_eq!(obs.out_ptrs[0][0], ptr_l);
            assert_eq!(obs.in_ptrs[0][1], ptr_r);
            assert_eq!(obs.out_ptrs[0][1], ptr_r);
            // Inactive bus 1 points to independent scratch (non-null, not equal to caller slices).
            assert_ne!(obs.in_ptrs[1][0], 0);
            assert_ne!(obs.in_ptrs[1][0], ptr_l);
            assert_ne!(obs.in_ptrs[1][0], ptr_r);
        }

        // 2. Activate sidechain bus 1 + enable silence-flag output clearing on ch 1.
        plugin.stop_processing().unwrap();
        plugin
            .set_bus_active(PublicMediaType::Audio, PublicBusDirection::Input, 1, true)
            .unwrap();
        state.lock().unwrap().mark_output_ch1_silent = true;
        plugin.start_processing().unwrap();

        let mut ip_l = [0.5f32; 16];
        let mut ip_r = [0.5f32; 16];
        let sc_l = [0.25f32; 16];
        let sc_r = [0.25f32; 16];
        {
            let mut bus0_chs: [&mut [f32]; 2] = [&mut ip_l, &mut ip_r];
            let sc_chs: [&[f32]; 2] = [&sc_l, &sc_r];
            let mut buses = [PlanarInPlaceBus::active(&mut bus0_chs)];
            let aux = [PlanarInputBus::active(&sc_chs)];
            let mut in_place = PlanarInPlaceBuffers::with_aux_inputs(&mut buses, &aux, 16);
            plugin.process_planar_in_place(&mut in_place).unwrap();
        }
        // Ch 0 got 0.5 * 2.0 + 0.25 = 1.25; ch 1 had silenceFlags set by plugin so host cleared it.
        assert!(ip_l.iter().all(|&v| (v - 1.25).abs() < 1e-6));
        assert!(ip_r.iter().all(|&v| v == 0.0));
        {
            let st = state.lock().unwrap();
            let obs = st.observations.last().unwrap();
            // Aux read-only sidechain slice must NEVER be passed directly as `*mut f32`.
            assert_ne!(obs.in_ptrs[1][0], sc_l.as_ptr() as usize);
        }

        // 3. Subsequent owned `process_audio` call must use restored internal buffers (not caller pointers).
        state.lock().unwrap().mark_output_ch1_silent = false;
        let mut owned = AudioBuffers::new(2, 2, 16, 48_000.0);
        owned.inputs[0].fill(0.1);
        owned.inputs[1].fill(0.2);
        plugin.process_audio(&mut owned).unwrap();
        assert!(owned.outputs[0].iter().all(|&v| (v - 0.2).abs() < 1e-6));
        assert!(owned.outputs[1].iter().all(|&v| (v - 0.4).abs() < 1e-6));
        {
            let st = state.lock().unwrap();
            let obs = st.observations.last().unwrap();
            assert_ne!(obs.in_ptrs[0][0], ptr_l);
            assert_ne!(obs.out_ptrs[0][0], ptr_l);
        }
    }

    #[test]
    fn in_place_planar_rejects_mismatched_shapes_and_short_slices() {
        // Mono input -> stereo output (asymmetric bus shape).
        let mut init = DynamicFixtureState::stereo_effect_with_sidechain_and_events();
        init.audio_inputs = vec![FixtureBusSpec {
            name: "Mono In".into(),
            channels: 1,
            bus_type: BusTypes_::kMain as BusType,
            flags: BusInfo_::BusFlags_::kDefaultActive as u32,
            arrangement: PublicSpeakerArrangement::MONO.raw(),
        }];
        let state = Arc::new(Mutex::new(init));
        let obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let mut plugin = assemble_plugin(
            obj.to_com_ptr::<IComponent>().unwrap(),
            obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            32,
        );
        assert!(!plugin.supports_in_place_processing());
        plugin.start_processing().unwrap();

        // In-place must fail with InvalidParameter before invoking processor.process.
        let mut ch_l = [0.5f32; 16];
        let mut ch_r = [0.5f32; 16];
        {
            let mut chs: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let mut buses = [PlanarInPlaceBus::active(&mut chs)];
            let mut in_place = PlanarInPlaceBuffers::new(&mut buses, 16);
            assert!(matches!(
                plugin.process_planar_in_place(&mut in_place),
                Err(Error::InvalidParameter(_))
            ));
        }
        assert!(state.lock().unwrap().observations.is_empty());

        // Short slice on out-of-place planar must also fail before invoking processor.process.
        let short_in = [0.5f32; 4];
        {
            let in_chs: [&[f32]; 1] = [&short_in];
            let mut out_chs: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let inputs = [PlanarInputBus::active(&in_chs)];
            let mut outputs = [PlanarOutputBus::active(&mut out_chs)];
            let mut planar = PlanarAudioBuffers::new(&inputs, &mut outputs, 16);
            assert!(matches!(
                plugin.process_planar(&mut planar),
                Err(Error::InvalidParameter(_))
            ));
        }
        assert!(state.lock().unwrap().observations.is_empty());

        // Valid out-of-place planar succeeds on mono-to-stereo!
        let mono_in = [0.5f32; 16];
        {
            let in_chs: [&[f32]; 1] = [&mono_in];
            let mut out_chs: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let inputs = [PlanarInputBus::active(&in_chs)];
            let mut outputs = [PlanarOutputBus::active(&mut out_chs)];
            let mut planar = PlanarAudioBuffers::new(&inputs, &mut outputs, 16);
            plugin.process_planar(&mut planar).unwrap();
        }
        assert!(ch_l.iter().all(|&v| (v - 1.0).abs() < 1e-6));
        assert!(ch_r.iter().all(|&v| (v - 1.0).abs() < 1e-6));
    }

    #[test]
    fn planar_and_in_place_safely_convert_for_f64_only_processors() {
        let mut init = DynamicFixtureState::stereo_effect_with_sidechain_and_events();
        init.audio_inputs.truncate(1); // stereo main only
        init.supports_f32 = false;
        init.supports_f64 = true;
        let state = Arc::new(Mutex::new(init));
        let obj = ComWrapper::new(DynamicAudioFixture {
            state: Arc::clone(&state),
        });
        let mut plugin = assemble_plugin(
            obj.to_com_ptr::<IComponent>().unwrap(),
            obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            obj.to_com_ptr::<IEditController>(),
            true,
            None,
            EditorProbePolicy::ProbeOnLoad,
            32,
        );
        let caps = plugin.capabilities().unwrap();
        assert_eq!(caps.sample_precision, SamplePrecision::F64);
        assert!(!caps.supports_f32);
        assert!(caps.supports_f64);
        // Zero-copy f32 in-place is disabled for f64 processors, yet safe conversion works!
        assert!(!caps.supports_in_place_processing);

        plugin.start_processing().unwrap();

        let mut ch_l = [0.25f32; 16];
        let mut ch_r = [-0.5f32; 16];
        let ptr_l = ch_l.as_mut_ptr() as usize;
        {
            let mut chs: [&mut [f32]; 2] = [&mut ch_l, &mut ch_r];
            let mut buses = [PlanarInPlaceBus::active(&mut chs)];
            let mut in_place = PlanarInPlaceBuffers::new(&mut buses, 16);
            plugin.process_planar_in_place(&mut in_place).unwrap();
        }
        assert!(ch_l.iter().all(|&v| (v - 0.5).abs() < 1e-6));
        assert!(ch_r.iter().all(|&v| (v + 1.0).abs() < 1e-6));
        // Processor received internal f64 buffers, NOT raw caller f32 pointers.
        let st = state.lock().unwrap();
        let obs = st.observations.last().unwrap();
        assert_ne!(obs.in_ptrs[0][0], ptr_l);
        assert_ne!(obs.out_ptrs[0][0], ptr_l);
    }

    #[test]
    fn lazy_editor_policy_skips_speculative_create_view_and_sizes_from_attached_view() {
        let state = Arc::new(Mutex::new(
            DynamicFixtureState::stereo_effect_with_sidechain_and_events(),
        ));
        let proc_obj = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let stats = Arc::new(EditorControllerStats::default());
        // One-shot, attach-dependent view: fails if createView is called more than once, and
        // returns kResultFalse from getSize before attached().
        let ctrl_obj = ComWrapper::new(SplitEditorController {
            stats: Arc::clone(&stats),
            max_views: 1,
            size: (640, 480),
            resizable: true,
        });
        let mut plugin = assemble_plugin(
            proc_obj.to_com_ptr::<IComponent>().unwrap(),
            proc_obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            ctrl_obj.to_com_ptr::<IEditController>(),
            false,
            None,
            EditorProbePolicy::Lazy,
            64,
        );
        let link = plugin.control_link().expect("in-process control link");

        // Zero speculative createView calls during load and capability/size/resize queries!
        assert_eq!(stats.create_view_calls.load(Ordering::Acquire), 0);
        assert_eq!(plugin.editor_probe_policy(), EditorProbePolicy::Lazy);
        assert_eq!(plugin.editor_capability(), EditorCapability::Unprobed);
        assert_eq!(link.editor_capability(), EditorCapability::Unprobed);
        assert!(!plugin.info().has_gui);
        assert!(!plugin.has_editor());
        assert!(!link.has_editor());
        assert!(!plugin.editor_can_resize());
        assert_eq!(plugin.attached_editor_can_resize(), None);
        assert_eq!(plugin.attached_editor_size().unwrap(), None);
        assert!(plugin.get_editor_size().is_err());
        assert_eq!(
            stats.create_view_calls.load(Ordering::Acquire),
            0,
            "lazy policy must not invoke createView before open_editor"
        );

        // Open real editor -> the ONE AND ONLY createView call!
        let mut dummy_parent = 0u8;
        let parent = unsafe { WindowHandle::from_raw((&mut dummy_parent as *mut u8).cast()) };
        plugin.open_editor(parent).unwrap();
        assert_eq!(stats.create_view_calls.load(Ordering::Acquire), 1);
        assert_eq!(stats.attach_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            stats.pre_attach_get_size_calls.load(Ordering::Acquire),
            0,
            "lazy policy must defer sizing until the view is attached"
        );
        assert!(plugin.is_editor_open());
        assert_eq!(plugin.editor_capability(), EditorCapability::Supported);
        assert_eq!(link.editor_capability(), EditorCapability::Supported);
        assert!(plugin.has_editor());
        assert!(link.has_editor());
        assert!(plugin.info().has_gui);
        assert_eq!(plugin.attached_editor_size().unwrap(), Some((640, 480)));
        assert_eq!(plugin.get_editor_size().unwrap(), (640, 480));
        assert_eq!(link.editor_size().unwrap().unwrap(), (640, 480));
        assert_eq!(plugin.attached_editor_can_resize(), Some(true));
        assert!(plugin.editor_can_resize());
        assert!(stats.post_attach_get_size_calls.load(Ordering::Acquire) >= 3);

        // Close editor -> removed() called, closed get_editor_size still avoids createView.
        plugin.close_editor().unwrap();
        assert_eq!(stats.remove_calls.load(Ordering::Acquire), 1);
        assert!(!plugin.is_editor_open());
        assert_eq!(plugin.attached_editor_size().unwrap(), None);
        assert!(plugin.get_editor_size().is_err());
        assert_eq!(stats.create_view_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn lazy_editor_repeat_open_close_null_view_and_probe_on_load_comparison() {
        let state = Arc::new(Mutex::new(
            DynamicFixtureState::stereo_effect_with_sidechain_and_events(),
        ));

        // 1. Repeat open/close under Lazy policy.
        let proc_obj = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let repeat_stats = Arc::new(EditorControllerStats::default());
        let repeat_ctrl = ComWrapper::new(SplitEditorController {
            stats: Arc::clone(&repeat_stats),
            max_views: 4,
            size: (500, 350),
            resizable: false,
        });
        let mut repeat_plugin = assemble_plugin(
            proc_obj.to_com_ptr::<IComponent>().unwrap(),
            proc_obj.to_com_ptr::<IAudioProcessor>().unwrap(),
            repeat_ctrl.to_com_ptr::<IEditController>(),
            false,
            None,
            EditorProbePolicy::Lazy,
            64,
        );
        let mut dummy_parent = 0u8;
        let parent_ptr = (&mut dummy_parent as *mut u8).cast();
        for cycle in 1..=2 {
            repeat_plugin
                .open_editor(unsafe { WindowHandle::from_raw(parent_ptr) })
                .unwrap();
            assert_eq!(
                repeat_stats.create_view_calls.load(Ordering::Acquire),
                cycle
            );
            assert_eq!(
                repeat_plugin.attached_editor_size().unwrap(),
                Some((500, 350))
            );
            repeat_plugin.close_editor().unwrap();
            assert_eq!(repeat_stats.remove_calls.load(Ordering::Acquire), cycle);
        }

        // 2. Controller that returns null from createView under Lazy policy: must NOT treat
        // unprobed state as GUI support, and open_editor must report a clear error + transition
        // capability to Unsupported.
        let null_proc = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let null_stats = Arc::new(EditorControllerStats::default());
        let null_ctrl = ComWrapper::new(SplitEditorController {
            stats: Arc::clone(&null_stats),
            max_views: 0,
            size: (400, 300),
            resizable: false,
        });
        let mut null_plugin = assemble_plugin(
            null_proc.to_com_ptr::<IComponent>().unwrap(),
            null_proc.to_com_ptr::<IAudioProcessor>().unwrap(),
            null_ctrl.to_com_ptr::<IEditController>(),
            false,
            None,
            EditorProbePolicy::Lazy,
            64,
        );
        assert_eq!(null_plugin.editor_capability(), EditorCapability::Unprobed);
        assert!(!null_plugin.has_editor());
        let err = null_plugin
            .open_editor(unsafe { WindowHandle::from_raw(parent_ptr) })
            .expect_err("null view must fail open_editor");
        assert!(
            err.to_string().contains("createView returned null"),
            "unexpected error: {err}"
        );
        assert_eq!(
            null_plugin.editor_capability(),
            EditorCapability::Unsupported
        );
        assert!(!null_plugin.has_editor());
        assert!(!null_plugin.info().has_gui);

        // 3. Default ProbeOnLoad preserves existing eager detection behavior (1 probe at load,
        // so a one-shot plugin's subsequent open_editor fails while a multi-view plugin succeeds).
        let eager_proc = ComWrapper::new(SplitProcessorOnly {
            state: Arc::clone(&state),
        });
        let eager_stats = Arc::new(EditorControllerStats::default());
        let eager_ctrl = ComWrapper::new(SplitEditorController {
            stats: Arc::clone(&eager_stats),
            max_views: 2,
            size: (700, 400),
            resizable: true,
        });
        let eager_plugin = assemble_plugin(
            eager_proc.to_com_ptr::<IComponent>().unwrap(),
            eager_proc.to_com_ptr::<IAudioProcessor>().unwrap(),
            eager_ctrl.to_com_ptr::<IEditController>(),
            false,
            None,
            EditorProbePolicy::ProbeOnLoad,
            64,
        );
        assert_eq!(eager_stats.create_view_calls.load(Ordering::Acquire), 1);
        assert!(eager_plugin.info().has_gui);
        assert!(eager_plugin.has_editor());
        assert_eq!(
            eager_plugin.editor_capability(),
            EditorCapability::Supported
        );
    }

    #[test]
    fn plugin_factory_outlives_terminate_and_drops_before_module() {
        check_factory_lifecycle(None);
    }

    #[test]
    fn current_class_defers_compatibility_until_after_initialize() {
        check_factory_lifecycle(Some("28282828282828282828282828282828"));
    }

    fn check_factory_lifecycle(requested: Option<&str>) {
        struct FactoryLifetimeComponent {
            factory_alive: Arc<AtomicBool>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for FactoryLifetimeComponent {
            type Interfaces = (IComponent, IAudioProcessor);
        }

        impl Drop for FactoryLifetimeComponent {
            fn drop(&mut self) {
                assert!(
                    self.factory_alive.load(Ordering::Acquire),
                    "IPluginFactory must still be alive when IComponent drops"
                );
                self.events.lock().unwrap().push("component_drop");
            }
        }

        impl IPluginBaseTrait for FactoryLifetimeComponent {
            unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
                self.events.lock().unwrap().push("component_initialize");
                kResultOk
            }

            unsafe fn terminate(&self) -> tresult {
                assert!(
                    self.factory_alive.load(Ordering::Acquire),
                    "IPluginFactory must still be alive during IComponent::terminate"
                );
                self.events.lock().unwrap().push("component_terminate");
                kResultOk
            }
        }

        impl IComponentTrait for FactoryLifetimeComponent {
            unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
                kNotImplemented
            }

            unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
                kResultOk
            }

            unsafe fn getBusCount(&self, _type: MediaType, _dir: BusDirection) -> int32 {
                0
            }

            unsafe fn getBusInfo(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _bus: *mut BusInfo,
            ) -> tresult {
                kInvalidArgument
            }

            unsafe fn getRoutingInfo(
                &self,
                _in_info: *mut RoutingInfo,
                _out_info: *mut RoutingInfo,
            ) -> tresult {
                kNotImplemented
            }

            unsafe fn activateBus(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _state: TBool,
            ) -> tresult {
                kResultOk
            }

            unsafe fn setActive(&self, _state: TBool) -> tresult {
                kResultOk
            }

            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kNotImplemented
            }

            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kNotImplemented
            }
        }

        impl IAudioProcessorTrait for FactoryLifetimeComponent {
            unsafe fn setBusArrangements(
                &self,
                _inputs: *mut SpeakerArrangement,
                _num_ins: int32,
                _outputs: *mut SpeakerArrangement,
                _num_outs: int32,
            ) -> tresult {
                kResultOk
            }

            unsafe fn getBusArrangement(
                &self,
                _dir: BusDirection,
                _index: int32,
                _arr: *mut SpeakerArrangement,
            ) -> tresult {
                kInvalidArgument
            }

            unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
                if symbolic_sample_size == SymbolicSampleSizes_::kSample32 as int32 {
                    kResultTrue
                } else {
                    kResultFalse
                }
            }

            unsafe fn getLatencySamples(&self) -> uint32 {
                0
            }

            unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
                kResultOk
            }

            unsafe fn setProcessing(&self, _state: TBool) -> tresult {
                kResultOk
            }

            unsafe fn process(&self, _data: *mut ProcessData) -> tresult {
                kResultOk
            }

            unsafe fn getTailSamples(&self) -> uint32 {
                0
            }
        }

        struct Compatibility(Arc<Mutex<Vec<&'static str>>>);

        impl Class for Compatibility {
            type Interfaces = (IPluginCompatibility,);
        }

        impl IPluginCompatibilityTrait for Compatibility {
            unsafe fn getCompatibilityJSON(&self, _stream: *mut IBStream) -> tresult {
                // Record the order instead of hanging on an early call like TICK (#69).
                self.0.lock().unwrap().push("compatibility_query");
                kResultFalse
            }
        }

        struct FactoryLifetimeFactory {
            factory_alive: Arc<AtomicBool>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for FactoryLifetimeFactory {
            type Interfaces = (IPluginFactory,);
        }

        impl Drop for FactoryLifetimeFactory {
            fn drop(&mut self) {
                self.factory_alive.store(false, Ordering::Release);
                self.events.lock().unwrap().push("factory_drop");
            }
        }

        impl IPluginFactoryTrait for FactoryLifetimeFactory {
            unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
                if info.is_null() {
                    return kInvalidArgument;
                }
                let info = &mut *info;
                *info = std::mem::zeroed();
                for (dst, &byte) in info.vendor.iter_mut().zip(b"MockVendor\0") {
                    *dst = byte as char8;
                }
                kResultOk
            }

            unsafe fn countClasses(&self) -> int32 {
                2
            }

            unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
                if !(0..2).contains(&index) || info.is_null() {
                    return kInvalidArgument;
                }
                let info = &mut *info;
                *info = std::mem::zeroed();
                let category = if index == 0 {
                    info.cid = [0x28 as char8; 16];
                    "Audio Module Class"
                } else {
                    info.cid = [0x29 as char8; 16];
                    "Plugin Compatibility Class"
                };
                info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
                for (dst, byte) in info.category.iter_mut().zip(category.bytes()) {
                    *dst = byte as char8;
                }
                for (dst, &byte) in info.name.iter_mut().zip(b"FactoryLifetimeMock\0") {
                    *dst = byte as char8;
                }
                kResultOk
            }

            unsafe fn createInstance(
                &self,
                cid: FIDString,
                _iid: FIDString,
                obj: *mut *mut std::ffi::c_void,
            ) -> tresult {
                if cid.is_null() || obj.is_null() {
                    return kInvalidArgument;
                }
                if *cid.cast::<TUID>() == [0x29 as char8; 16] {
                    self.events.lock().unwrap().push("compatibility_create");
                    *obj = ComWrapper::new(Compatibility(Arc::clone(&self.events)))
                        .to_com_ptr::<IPluginCompatibility>()
                        .unwrap()
                        .into_raw()
                        .cast();
                    return kResultOk;
                }
                let component = ComWrapper::new(FactoryLifetimeComponent {
                    factory_alive: Arc::clone(&self.factory_alive),
                    events: Arc::clone(&self.events),
                });
                let ptr = component
                    .to_com_ptr::<IComponent>()
                    .expect("mock implements IComponent")
                    .into_raw();
                *obj = ptr.cast();
                kResultOk
            }
        }

        struct FactoryLifetimeModule {
            path: PathBuf,
            factory_alive: Arc<AtomicBool>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl VstModule for FactoryLifetimeModule {
            fn get_factory(&self) -> Result<*mut IPluginFactory> {
                self.factory_alive.store(true, Ordering::Release);
                let factory = ComWrapper::new(FactoryLifetimeFactory {
                    factory_alive: Arc::clone(&self.factory_alive),
                    events: Arc::clone(&self.events),
                });
                Ok(factory
                    .to_com_ptr::<IPluginFactory>()
                    .expect("mock implements IPluginFactory")
                    .into_raw())
            }

            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for FactoryLifetimeModule {
            fn drop(&mut self) {
                assert!(
                    !self.factory_alive.load(Ordering::Acquire),
                    "IPluginFactory must be released before VstModule unloads"
                );
                self.events.lock().unwrap().push("module_drop");
            }
        }

        let factory_alive = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let module = FactoryLifetimeModule {
            path: PathBuf::from("/fake/factory-lifetime.vst3"),
            factory_alive: Arc::clone(&factory_alive),
            events: Arc::clone(&events),
        };

        let plugin = PluginImpl::load_from_module(
            Path::new("/fake/factory-lifetime.vst3"),
            Box::new(module),
            requested,
            None,
            crate::host::ConnectionPolicy::Proxy,
            EditorProbePolicy::Lazy,
        )
        .expect("mock plugin should load");

        assert!(
            factory_alive.load(Ordering::Acquire),
            "IPluginFactory must remain alive after PluginImpl::load completes"
        );

        drop(plugin);

        assert!(
            !factory_alive.load(Ordering::Acquire),
            "IPluginFactory must be released when PluginImpl drops"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "component_initialize",
                "compatibility_create",
                "compatibility_query",
                "component_terminate",
                "component_drop",
                "factory_drop",
                "module_drop",
            ]
        );
    }

    #[test]
    fn control_link_in_flight_com_call_delays_terminate_and_module_drop() {
        let entered_get_param = Arc::new(std::sync::Barrier::new(2));
        let release_get_param = Arc::new(std::sync::Barrier::new(2));
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        struct BlockingComponent {
            entered: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for BlockingComponent {
            type Interfaces = (IComponent, IAudioProcessor, IEditController);
        }

        impl IPluginBaseTrait for BlockingComponent {
            unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
                kResultOk
            }
            unsafe fn terminate(&self) -> tresult {
                self.events.lock().unwrap().push("terminate");
                kResultOk
            }
        }

        impl IComponentTrait for BlockingComponent {
            unsafe fn getControllerClassId(&self, _class_id: *mut TUID) -> tresult {
                kNotImplemented
            }
            unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
                kResultOk
            }
            unsafe fn getBusCount(&self, _type: MediaType, _dir: BusDirection) -> int32 {
                0
            }
            unsafe fn getBusInfo(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _bus: *mut BusInfo,
            ) -> tresult {
                kInvalidArgument
            }
            unsafe fn getRoutingInfo(
                &self,
                _in_info: *mut RoutingInfo,
                _out_info: *mut RoutingInfo,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn activateBus(
                &self,
                _type: MediaType,
                _dir: BusDirection,
                _index: int32,
                _state: TBool,
            ) -> tresult {
                kResultOk
            }
            unsafe fn setActive(&self, _state: TBool) -> tresult {
                kResultOk
            }
            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kNotImplemented
            }
            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kNotImplemented
            }
        }

        impl IAudioProcessorTrait for BlockingComponent {
            unsafe fn setBusArrangements(
                &self,
                _inputs: *mut SpeakerArrangement,
                _num_ins: int32,
                _outputs: *mut SpeakerArrangement,
                _num_outs: int32,
            ) -> tresult {
                kResultOk
            }
            unsafe fn getBusArrangement(
                &self,
                _dir: BusDirection,
                _index: int32,
                _arr: *mut SpeakerArrangement,
            ) -> tresult {
                kInvalidArgument
            }
            unsafe fn canProcessSampleSize(&self, symbolic_sample_size: int32) -> tresult {
                if symbolic_sample_size == SymbolicSampleSizes_::kSample32 as int32 {
                    kResultTrue
                } else {
                    kResultFalse
                }
            }
            unsafe fn getLatencySamples(&self) -> uint32 {
                0
            }
            unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
                kResultOk
            }
            unsafe fn setProcessing(&self, _state: TBool) -> tresult {
                kResultOk
            }
            unsafe fn process(&self, _data: *mut ProcessData) -> tresult {
                kResultOk
            }
            unsafe fn getTailSamples(&self) -> uint32 {
                0
            }
        }

        impl IEditControllerTrait for BlockingComponent {
            unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
                kResultOk
            }
            unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
                kNotImplemented
            }
            unsafe fn getParameterCount(&self) -> int32 {
                1
            }
            unsafe fn getParameterInfo(
                &self,
                _param_index: int32,
                _info: *mut ParameterInfo,
            ) -> tresult {
                kInvalidArgument
            }
            unsafe fn getParamStringByValue(
                &self,
                _id: ParamID,
                _value_normalized: ParamValue,
                _string: *mut String128,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn getParamValueByString(
                &self,
                _id: ParamID,
                _string: *mut TChar,
                _value_normalized: *mut ParamValue,
            ) -> tresult {
                kNotImplemented
            }
            unsafe fn normalizedParamToPlain(
                &self,
                _id: ParamID,
                value_normalized: ParamValue,
            ) -> ParamValue {
                value_normalized
            }
            unsafe fn plainParamToNormalized(
                &self,
                _id: ParamID,
                plain_value: ParamValue,
            ) -> ParamValue {
                plain_value
            }
            unsafe fn getParamNormalized(&self, _id: ParamID) -> ParamValue {
                self.events.lock().unwrap().push("get_param_enter");
                self.entered.wait();
                self.release.wait();
                self.events.lock().unwrap().push("get_param_exit");
                0.75
            }
            unsafe fn setParamNormalized(&self, _id: ParamID, _value: ParamValue) -> tresult {
                kResultOk
            }
            unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
                kResultOk
            }
            unsafe fn createView(&self, _name: FIDString) -> *mut IPlugView {
                ptr::null_mut()
            }
        }

        struct BlockingFactory {
            entered: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl Class for BlockingFactory {
            type Interfaces = (IPluginFactory,);
        }

        impl IPluginFactoryTrait for BlockingFactory {
            unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
                if info.is_null() {
                    return kInvalidArgument;
                }
                *info = std::mem::zeroed();
                kResultOk
            }
            unsafe fn countClasses(&self) -> int32 {
                1
            }
            unsafe fn getClassInfo(&self, index: int32, info: *mut PClassInfo) -> tresult {
                if index != 0 || info.is_null() {
                    return kInvalidArgument;
                }
                let info = &mut *info;
                *info = std::mem::zeroed();
                info.cid = [0x44 as char8; 16];
                info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
                for (dst, &byte) in info.category.iter_mut().zip(b"Audio Module Class\0") {
                    *dst = byte as char8;
                }
                for (dst, &byte) in info.name.iter_mut().zip(b"BlockingMock\0") {
                    *dst = byte as char8;
                }
                kResultOk
            }
            unsafe fn createInstance(
                &self,
                _cid: FIDString,
                _iid: FIDString,
                obj: *mut *mut std::ffi::c_void,
            ) -> tresult {
                let comp = ComWrapper::new(BlockingComponent {
                    entered: Arc::clone(&self.entered),
                    release: Arc::clone(&self.release),
                    events: Arc::clone(&self.events),
                });
                *obj = comp.to_com_ptr::<IComponent>().unwrap().into_raw().cast();
                kResultOk
            }
        }

        struct BlockingModule {
            path: PathBuf,
            entered: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl VstModule for BlockingModule {
            fn get_factory(&self) -> Result<*mut IPluginFactory> {
                let factory = ComWrapper::new(BlockingFactory {
                    entered: Arc::clone(&self.entered),
                    release: Arc::clone(&self.release),
                    events: Arc::clone(&self.events),
                });
                Ok(factory.to_com_ptr::<IPluginFactory>().unwrap().into_raw())
            }
            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for BlockingModule {
            fn drop(&mut self) {
                self.events.lock().unwrap().push("module_drop");
            }
        }

        let plugin = PluginImpl::load_from_module(
            Path::new("/fake/blocking.vst3"),
            Box::new(BlockingModule {
                path: PathBuf::from("/fake/blocking.vst3"),
                entered: Arc::clone(&entered_get_param),
                release: Arc::clone(&release_get_param),
                events: Arc::clone(&events),
            }),
            None,
            None,
            crate::host::ConnectionPolicy::Proxy,
            EditorProbePolicy::Lazy,
        )
        .expect("load blocking mock");
        let link = plugin.control_link().expect("control_link");

        // Move `plugin` to another thread to simulate audio/owner thread dropping it while
        // the control thread (this thread) is inside `link.get_parameter(0)`.
        let entered_bg = Arc::clone(&entered_get_param);
        let release_bg = Arc::clone(&release_get_param);
        let events_bg = Arc::clone(&events);
        let dropper = thread::spawn(move || {
            entered_bg.wait();
            // Spawn a short delay thread to release the COM call AFTER `drop(plugin)` has had a
            // chance to run — proving `drop(plugin)` genuinely blocks on the call gate rather
            // than racing ahead into `terminate()` / `module_drop`.
            let releaser = thread::spawn(move || {
                thread::sleep(std::time::Duration::from_millis(20));
                assert!(
                    !events_bg.lock().unwrap().contains(&"terminate"),
                    "terminate must not run while ControlLink COM call is in flight"
                );
                release_bg.wait();
            });
            drop(plugin);
            releaser.join().unwrap();
        });

        let val = link.get_parameter(0).expect("in-flight get_parameter");
        assert!((val - 0.75).abs() < 1e-6);
        dropper.join().unwrap();

        // Subsequent calls after drop cleanly report gone/no controller.
        assert!(link.get_parameter(0).is_err());

        let log = events.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "get_param_enter",
                "get_param_exit",
                "terminate",
                "module_drop"
            ]
        );
    }
}
